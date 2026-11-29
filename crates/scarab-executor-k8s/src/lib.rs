//! Kubernetes adapter for the [`scarab_engine::Executor`] port (ADR-0004).
//!
//! Each Step runs as **one bare Pod** with `restartPolicy: Never` — a clean,
//! individually-addressable, re-creatable object. The orchestrator owns retries
//! (ADR-0020); this adapter only creates the Pod, reflects its status, and
//! deletes it on cancel. `launch` is **idempotent on the step's fence**: the Pod
//! name is derived deterministically from `{run, step, attempt}`, so a relaunch
//! after a control-plane crash re-attaches to the existing Pod rather than
//! starting a second one (the double-effect guard, ADR-0021).

/// The workspace token codec (ADR-0061): minted here for a Step Pod, verified
/// by the workspace service. Mint and verify live in ONE module on purpose —
/// the results token's message format is duplicated across two crates and that
/// is a standing drift hazard, not a pattern to copy.
mod author_overlay;
pub mod cache_home;
pub mod workspace_token;

pub use author_overlay::{
    author_overlay_refusals, AuthorOverlayConfig, AUTHOR_OVERLAY_FIELDS, DEFAULT_AUTHOR_LABEL_KEYS,
    RESERVED_METADATA_PREFIXES,
};

use async_trait::async_trait;
use futures::io::AsyncBufRead;
use futures::AsyncReadExt;
use k8s_openapi::api::core::v1::{
    Capabilities, Container, ContainerPort, EmptyDirVolumeSource, EnvVar, ExecAction,
    HTTPGetAction, Pod, PodSpec, Probe, ResourceRequirements, SeccompProfile, SecurityContext,
    Service, ServicePort, ServiceSpec, TCPSocketAction, Volume, VolumeMount,
};
use k8s_openapi::api::networking::v1::{
    NetworkPolicy, NetworkPolicyIngressRule, NetworkPolicyPeer, NetworkPolicyPort,
    NetworkPolicySpec,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::api::{Api, AttachParams, DeleteParams, LogParams, Patch, PatchParams, PostParams};
use std::sync::Arc;

use scarab_engine::ports::{
    ExecHandle, ExecState, FailureClass, LogChunks, LogFrom, LogSourceRef, LogSourceState,
};
use scarab_engine::{ExecError, Executor, InfraCondition, RunId, StepRun, StepSpec};
use scarab_storage::Cas;

/// The step container's name in every step Pod (see [`build_pod`]). The log tail
/// pins the source to this container so a results-egress sidecar (ADR-0042) never
/// pollutes the step's log stream.
const STEP_CONTAINER: &str = "step";

/// The container name in a standalone shared-service Pod (see [`build_service_pod`]).
/// The service log tail pins its source to this container (ADR-0058 evidence).
const SERVICE_POD_CONTAINER: &str = "service";

/// How many bytes the log tail reads per chunk before handing it to the pipeline.
/// A modest buffer keeps live-tail latency low without a syscall per line.
const LOG_CHUNK_BYTES: usize = 8 * 1024;

/// Default graceful-cancel window: SIGTERM, then SIGKILL after this many seconds.
const CANCEL_GRACE_SECS: i64 = 30;

/// What a Step Pod needs to fetch its own input snapshots (ADR-0061 s3-feed).
///
/// Present ⇒ a Step with `needs:` gets a **Scarab-owned** init container
/// ([`DEFAULT_WSFETCH_IMAGE`]) that dials the workspace service directly.
/// Absent ⇒ such a Step **cannot be launched at all**
/// ([`workspace_feed_is_satisfiable`]), and that is deliberate: the
/// control-plane `kubectl exec` tar tunnel this replaced is deleted, not kept as
/// a fallback. ADR-0061 D2.3 draws that line explicitly — an eager path is
/// permitted as a *temporally ordered replacement*, never as a runtime branch,
/// because a fallback that works is a fallback that becomes permanent.
///
/// ⚠ **ADR-0061 s3-feed: DELETE ME with the node driver (git-bug 0628369).**
/// This whole type is the stepping stone. The driver mounts a snapshot lazily as
/// a read-only lower layer, at which point there is no fetcher, no image, and no
/// eager copy of anything.
#[derive(Debug, Clone)]
pub struct WorkspaceFetch {
    /// Base URL of the workspace service **as a Pod sees it** (in the chart,
    /// the Depot's Service).
    pub url: String,
    /// HMAC secret the workspace token is minted with — the same secret the
    /// service verifies with. Never the results-egress secret: see
    /// [`workspace_token`] for the three reasons that reuse is refused.
    pub token_secret: Vec<u8>,
    /// The fetcher image. Digest-pin in production, exactly like the clone image.
    pub fetcher_image: String,
    /// Requests==limits for BOTH wsfetch helper containers (the fetch init
    /// container and the egress hold/drain sidecar) — ticket 16a7768 item 1:
    /// the drain hashes and uploads the whole workspace inside the Pod, and a
    /// helper with no requests was invisible to the scheduler and first
    /// against the wall under node pressure (an OOM-kill classifies Transient
    /// and loops). Operator-owned (`SCARAB_WSFETCH_CPU_MILLIS` /
    /// `SCARAB_WSFETCH_MEMORY_MIB`, chart `workspace.helper*`), never
    /// per-pipeline. An axis left empty gets the defaults in
    /// [`helper_resource_requirements`] (git-bug e8b5967: a container with
    /// no requests or memory limit is refused by clusters that enforce a
    /// require-resource-limits policy).
    ///
    /// A configured memory limit also derives the drain's upload byte budget
    /// ([`scarab_workspace_client::TRANSFER_BYTE_BUDGET_ENV`] = half the
    /// limit), so the two cannot be raised apart. Residual, disclosed: the
    /// drain whole-reads each file, so a SINGLE output file approaching the
    /// limit needs the knob raised.
    pub helper_resources: scarab_pipeline::Resources,
    /// Each Cache's home Depot replica (git-bug 12e2f6b). `None` (one Depot
    /// replica, or no per-replica address configured) = caches use `url` like
    /// everything else.
    pub cache_home: Option<cache_home::CacheHome>,
}

impl WorkspaceFetch {
    /// The home URL the drain saves the Step's Cache to: the home of the
    /// Step's own key, when it resolved and the Depot has more than one
    /// replica. A later restore of that key asks the same replica.
    fn cache_save_home_url(&self, spec: &StepSpec) -> Option<String> {
        let key = spec.cache.as_ref()?.key.as_ref()?;
        self.cache_home.as_ref()?.url_for(key)
    }

    /// The home URL the fetcher restores the Step's Cache from: the home of
    /// the key the restore hints were found under. That is the Step's own
    /// key, or the default branch's key when the Run's own scope missed
    /// (`fallback_key`), whose entries were saved to a different replica.
    fn cache_restore_home_url(&self, spec: &StepSpec) -> Option<String> {
        let cache = spec.cache.as_ref()?;
        let own = cache.key.as_ref()?;
        let key = cache.fallback_key.as_ref().unwrap_or(own);
        self.cache_home.as_ref()?.url_for(key)
    }
}

/// Configuration for the trusted per-Pod results-egress sidecar (ADR-0042). When
/// present, each step Pod gains a shared `/scarab/results` volume and a sidecar
/// that reads the step's `<name>.json` files and does a confirmed, fence-token-
/// authenticated write to the control plane's results API. Absent = no capture
/// (the executor's `results` stays empty).
#[derive(Debug, Clone)]
pub struct ResultsEgress {
    /// Base URL of the control-plane results API (e.g. `http://scarab-server`).
    pub base_url: String,
    /// HMAC secret shared with the server; mints the per-step fence token.
    pub token_secret: Vec<u8>,
    /// The sidecar image (sh + curl + jq; its entrypoint script performs the
    /// drain + confirmed POST, see `docker/sidecar`). Kept configurable so the
    /// image is a deploy concern.
    pub sidecar_image: String,
}

/// Operator-owned placement config (ADR-0055): the cluster **baseline** stamped
/// onto every step Pod plus the named **PlacementProfile** registry a step selects
/// from. Owned by the operator (server/executor config), never by a pipeline.
/// Default (empty) = no placement mutation, preserving the pre-0055 behavior.
/// Deserializable so an operator supplies it as one gitops-managed file
/// (`SCARAB_PLACEMENT_CONFIG_FILE`), never in a pipeline.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PlacementConfig {
    /// A raw **Pod** fragment (`{"spec": {"tolerations": …}}`, not a bare
    /// pod-spec) merge-patched onto **every** step Pod first — the pain-killer
    /// for tainted clusters (default tolerations/nodeSelector). A key other than
    /// `metadata`/`spec` is dropped silently when the merged Pod is decoded.
    /// `None` = no baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<serde_json::Value>,
    /// Default container resources applied when a step requests none. A step's own
    /// `resources` wins per-field.
    #[serde(default)]
    pub default_resources: scarab_pipeline::Resources,
    /// The named profile registry. A step's `placement_profiles` are resolved
    /// against this by name; an unknown name fails the launch (fail-closed).
    #[serde(default)]
    pub profiles: Vec<scarab_pipeline::PlacementProfile>,
    /// The label, annotation and toleration keys a step author's
    /// `k8s_overlay` may set. Unset: the shipped default, which lists no
    /// annotation or toleration key and the label keys in
    /// [`DEFAULT_AUTHOR_LABEL_KEYS`].
    #[serde(default)]
    pub author_overlay: AuthorOverlayConfig,
}

impl PlacementConfig {
    /// The checks the server makes when it loads the config: a profile that
    /// carries a registry credential (`registry_auth_only`) cannot be the
    /// `default`, which a Step gets without naming any; and each
    /// `author_overlay` entry is a key, `prefix/*` or `*`.
    pub fn validate(&self) -> Result<(), String> {
        self.author_overlay.validate()?;
        for p in &self.profiles {
            if p.default && p.registry_auth_only {
                return Err(format!(
                    "placement profile `{}` sets both `default` and `registry_auth_only`; a \
                     profile that carries a registry credential cannot be the default",
                    p.name
                ));
            }
        }
        Ok(())
    }

    /// What the server warns about when it loads the config: an
    /// `author_overlay` entry that covers reserved keys (it has no effect),
    /// and `default_resources` that sets one axis only.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = self.author_overlay.warnings();
        out.extend(self.resource_warnings());
        out
    }

    /// `memory_mib` becomes both the memory request and the memory limit, so
    /// the fields a step container can miss are `requests.memory` +
    /// `limits.memory` (cpu set alone) or `requests.cpu` (memory set alone).
    /// Both set, or neither, is no warning.
    fn resource_warnings(&self) -> Vec<String> {
        let d = &self.default_resources;
        let (set, unset, fields) = match (d.cpu_millis, d.memory_mib) {
            (Some(_), None) => (
                "cpu_millis",
                "memory_mib",
                "requests.memory and limits.memory",
            ),
            (None, Some(_)) => ("memory_mib", "cpu_millis", "requests.cpu"),
            _ => return Vec::new(),
        };
        vec![format!(
            "placement config: default_resources sets {set} but not {unset}, so a step \
             container whose step sets no {unset} has no {fields}; a cluster that requires \
             resource limits (e.g. a Kyverno require-resource-limits policy) will refuse \
             its step Pods"
        )]
    }

    /// What Run creation refuses in a Step's `placement_profiles`, one
    /// message per name, each naming the Step: a name the registry does not
    /// hold, and a `registry_auth_only` profile on a Step without
    /// `registry_auth`. Both come from the Pipeline file and no retry of the
    /// launch changes them, so the author learns of them when the Run is
    /// created. The launch checks them again ([`apply_placement`]).
    pub fn profile_refusals(
        &self,
        step: &str,
        names: &[String],
        registry_auth: bool,
    ) -> Vec<String> {
        names
            .iter()
            .filter_map(|name| match self.profile(name) {
                None => Some(self.unknown_profile(step, name)),
                Some(p) if p.registry_auth_only && !registry_auth => {
                    Some(registry_auth_only_refusal(step, name))
                }
                Some(_) => None,
            })
            .collect()
    }

    /// The refusal for a profile name the registry does not hold. It names
    /// the step and the name the author wrote, and no other profile: the
    /// repo author reads it, and naming a bogus profile must not list the
    /// operator's profiles (git-bug 387f0a3).
    fn unknown_profile(&self, step: &str, name: &str) -> String {
        format!(
            "step `{step}` names placement profile `{name}`, which is not in the operator's \
             placement config"
        )
    }

    fn profile(&self, name: &str) -> Option<&scarab_pipeline::PlacementProfile> {
        // The shared named-registry lookup (ADR-0065 consequence): two
        // operator profile types exist now, so the machinery lives in
        // scarab-pipeline instead of being copy-pasted per kind. Same
        // behavior as the local `find` it replaces.
        scarab_pipeline::profile_named(&self.profiles, name)
    }
}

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
    /// Global default step deadline in seconds (ADR-0047), applied when a step
    /// declares no `timeout:`. Default 1h.
    default_step_timeout_secs: u32,
    /// How long a step Pod the scheduler calls Unschedulable stays
    /// `Pending` before it fails (git-bug 1166c30): stamped on each Pod as
    /// [`ANNOTATION_UNSCHEDULABLE_GRACE`] and read by the verdict.
    unschedulable_grace_secs: u32,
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
}

impl K8sExecutor {
    pub fn new(namespace: impl Into<String>) -> Self {
        Self {
            client: None,
            stream_client: None,
            log_client: None,
            namespace: namespace.into(),
            results_egress: None,
            default_step_timeout_secs: DEFAULT_STEP_TIMEOUT_SECS,
            unschedulable_grace_secs: DEFAULT_UNSCHEDULABLE_GRACE_SECS,
            workspace_cas: None,
            workspace_fetch: None,
            workspace_depot: None,
            artifact_store: None,
            placement: PlacementConfig::default(),
            ws_drain_fallback_anchors: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    pub fn with_client(namespace: impl Into<String>, client: kube::Client) -> Self {
        Self {
            stream_client: Some(client.clone()),
            log_client: Some(client.clone()),
            client: Some(client),
            namespace: namespace.into(),
            results_egress: None,
            default_step_timeout_secs: DEFAULT_STEP_TIMEOUT_SECS,
            unschedulable_grace_secs: DEFAULT_UNSCHEDULABLE_GRACE_SECS,
            workspace_cas: None,
            workspace_fetch: None,
            workspace_depot: None,
            artifact_store: None,
            placement: PlacementConfig::default(),
            ws_drain_fallback_anchors: std::sync::Mutex::new(std::collections::HashMap::new()),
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

    /// Pods through the client for followed log reads
    /// ([`LOG_FOLLOW_READ_TIMEOUT`]).
    fn log_pods(&self) -> Result<Api<Pod>, ExecError> {
        let client = self.log_client.clone().ok_or(ExecError::Unavailable)?;
        Ok(Api::namespaced(client, &self.namespace))
    }

    /// The Pod whose `container` log a tail is about to read, checked: it
    /// carries the [`VALUE_LEDGER_LABEL`] (else
    /// [`ExecError::NotLedgerComplete`]: a server that keeps no value ledger
    /// made it, so its secret values are not known and its log is not
    /// stored), and it has a node (else a `PodScheduling` reason, git-bug
    /// 1dee2f3: Kubernetes answers a log request for a Pod with no node with
    /// an empty stream, not an error, so a tail opened then would read
    /// nothing and stop). The log is then read from this Pod's uid, so the
    /// label check and the read are about the same object. A Pod that is
    /// gone is left to the log request to report.
    async fn ledger_pod(&self, pod: &str, container: &str) -> Result<Option<Pod>, ExecError> {
        let found = self
            .pods()?
            .get_opt(pod)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        match found {
            Some(p) if !has_value_ledger_label(&p) => Err(ExecError::NotLedgerComplete(format!(
                "pod \"{pod}\" was not started by a server that keeps a value ledger"
            ))),
            Some(p) if !has_node(&p) => Err(ExecError::Other(format!(
                "container \"{container}\" in pod \"{pod}\" is waiting to start: PodScheduling: \
                 the Pod has no node yet"
            ))),
            other => Ok(other),
        }
    }

    /// Open a followed read of `container` in the checked Pod `pod`. The
    /// read errors when no byte arrives for [`LOG_FOLLOW_READ_TIMEOUT`]; the
    /// tail then opens it again and compares what it reads with what it
    /// stored.
    async fn open_ledger_log(
        &self,
        pod: &str,
        container: &str,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        let checked = self.ledger_pod(pod, container).await?;
        let pods = self.log_pods()?;
        let reader = pods
            .log_stream(pod, &follow_params(container, LogFrom::Start))
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        // The read is of the Pod checked above only: one that was deleted
        // and made again (another uid) since the check is read next time.
        if let Some(checked) = checked {
            let now = self
                .pods()?
                .get_opt(pod)
                .await
                .map_err(|e| ExecError::Other(e.to_string()))?;
            if now.as_ref().and_then(|p| p.metadata.uid.as_ref()) != checked.metadata.uid.as_ref() {
                return Err(ExecError::Other(format!(
                    "pod \"{pod}\" was replaced while its log was opened"
                )));
            }
        }
        Ok(Some(Box::new(PodLogChunks {
            reader: Box::pin(reader),
        })))
    }

    /// The most recent `Warning` Event about `pod`, as a bounded message — the
    /// text `kubectl describe pod` prints under Events, and the only place
    /// `FailedScheduling` / `FailedMount` / `FailedCreatePodSandBox` detail
    /// exists. The Pod object itself does not carry it.
    ///
    /// Read on the observer's cadence and only when the Pod's own status left
    /// the message blank, so this is not a per-tick cost on healthy steps. The
    /// caller treats every error here as "no message" — a missing RBAC grant
    /// must degrade the diagnosis, never the run.
    ///
    /// `scheduled_at` is when the Pod was bound to a node, if it has been:
    /// see [`latest_warning_message`] for why events before it are dropped.
    async fn pod_warning_event(
        &self,
        pod: &str,
        scheduled_at: Option<k8s_openapi::jiff::Timestamp>,
    ) -> Result<Option<String>, ExecError> {
        use k8s_openapi::api::core::v1::Event;
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let events: Api<Event> = Api::namespaced(client, &self.namespace);
        // Events are namespaced and keyed to the object they describe; the field
        // selector keeps this to the one Pod rather than listing the namespace.
        let params = kube::api::ListParams::default()
            .fields(&format!("involvedObject.name={pod}"))
            .limit(64);
        let list = events
            .list(&params)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Ok(latest_warning_message(list.items, scheduled_at))
    }

    /// Upsert every per-Pod Secret a step may need before it can run: the forge
    /// credential (ADR-0076 §9), the per-attempt OIDC token (ADR-0015), and a build
    /// step's registry dockerconfig (ADR-0018). Each helper is a no-op when the
    /// step doesn't use that credential. Idempotent (create-or-replace), so it
    /// is safe on the fresh-create path, on re-drive re-attach, and after a
    /// create-409 race — every path that ends with an existing Pod must call
    /// this, or the Pod can mount a Secret that never gets created (FailedMount).
    async fn ensure_step_secrets(
        &self,
        pod_name: &str,
        pod: &Pod,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<(), ExecError> {
        self.ensure_forge_token_secret(pod_name, pod, spec).await?;
        self.ensure_step_secrets_secret(pod_name, pod, spec).await?;
        self.ensure_registry_secret(pod_name, pod, spec).await?;
        self.ensure_oidc_secret(pod_name, pod, spec).await?;
        self.ensure_workspace_secret(pod_name, pod, step, spec)
            .await?;
        Ok(())
    }

    /// Upsert the per-Pod Secret carrying the **workspace token** (ADR-0061):
    /// mounted read-only on tmpfs at [`workspace_token::WORKSPACE_SECRETS_MOUNT_PATH`],
    /// pointed at by `SCARAB_WORKSPACE_TOKEN_FILE`, and held only by the fetcher
    /// init container — never by the untrusted step container.
    ///
    /// Re-minted on every call, exactly like the forge credential, because the
    /// token carries an **expiry**: a Pod adopted by a re-drive twenty minutes
    /// later must not present a token that expired while it was Pending.
    /// [`workspace_token::mint`] is deterministic in its claims, so a re-mint at
    /// the same instant is byte-identical and the replace is a no-op.
    ///
    /// Minted for **every** workspace step since ADR-0061 s3-drain — there used
    /// to be an inputs-empty early return ("no inputs ⇒ no fetch ⇒ no
    /// credential"), and it was correct while the token's only reader was the
    /// fetcher. The egress helper now presents this token to POST/authorise the
    /// drain against the Depot, and every workspace step drains, inputs or not.
    /// A step with no inputs gets a token whose readable-roots set is empty:
    /// it can prove its fence, and read nothing.
    async fn ensure_workspace_secret(
        &self,
        pod_name: &str,
        pod: &Pod,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<(), ExecError> {
        if self.workspace_cas.is_none() {
            return Ok(());
        }
        let Some(fetch) = &self.workspace_fetch else {
            return Ok(());
        };
        let token = self.mint_workspace_token(fetch, step, spec);
        self.put_workspace_token_secret(pod_name, Some(pod), token)
            .await
    }

    /// Create-or-replace the per-Pod workspace-token Secret. Shared by the step
    /// path and the debug Pod so there is exactly one place that decides the
    /// Secret's name, key and owner reference.
    async fn put_workspace_token_secret(
        &self,
        pod_name: &str,
        pod: Option<&Pod>,
        token: String,
    ) -> Result<(), ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        let secret = k8s_openapi::api::core::v1::Secret {
            metadata: ObjectMeta {
                name: Some(workspace_secret_name(pod_name)),
                namespace: Some(self.namespace.clone()),
                owner_references: pod.and_then(|p| p.metadata.uid.clone()).map(|uid| {
                    vec![
                        k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
                            api_version: "v1".into(),
                            kind: "Pod".into(),
                            name: pod_name.to_string(),
                            uid,
                            ..Default::default()
                        },
                    ]
                }),
                ..Default::default()
            },
            string_data: Some(std::collections::BTreeMap::from([(
                workspace_token::WORKSPACE_TOKEN_KEY.to_string(),
                token,
            )])),
            ..Default::default()
        };
        match secrets.create(&PostParams::default(), &secret).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(ae)) if ae.code == 409 => secrets
                .replace(
                    &workspace_secret_name(pod_name),
                    &PostParams::default(),
                    &secret,
                )
                .await
                .map(|_| ())
                .map_err(|e| ExecError::Launch(format!("workspace secret: {e}"))),
            Err(e) => Err(ExecError::Launch(format!("workspace secret: {e}"))),
        }
    }

    /// The debug Pod's workspace token: the same codec, fenced to the step being
    /// reproduced with attempt `debug`, and scoped to the ONE snapshot root it
    /// re-materialises. Not [`Scope::Browse`](workspace_token::Scope::Browse) —
    /// browse tokens are minted by the control plane for itself and are not root
    /// limited, and a debug Pod is a Pod.
    fn mint_debug_workspace_token(
        &self,
        fetch: &WorkspaceFetch,
        step: &StepRun,
        root: &str,
        ttl_secs: u64,
    ) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let exp = workspace_token::expiry_for(now, u32::try_from(ttl_secs).unwrap_or(u32::MAX));
        let claims = workspace_token::step_claims(
            workspace_token::Fence {
                run: step.run.0.clone(),
                step: step.step.0.clone(),
                attempt: "debug".to_string(),
            },
            exp,
            vec![root.to_string()],
        );
        workspace_token::mint(&fetch.token_secret, &claims)
    }

    /// Mint the fence-scoped, expiring, root-limited workspace token for a Step
    /// (claims built by [`step_token_claims`]).
    fn mint_workspace_token(
        &self,
        fetch: &WorkspaceFetch,
        step: &StepRun,
        spec: &StepSpec,
    ) -> String {
        let attempt = step
            .current_attempt()
            .map(|a| a.id.0.clone())
            .unwrap_or_else(|| "0".to_string());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        // The Pod's own deadline (provisioning + timeout, see `build_pod`):
        // the fetch runs during provisioning and the drain after the step,
        // so the token must outlive both (git-bug cfb5edb).
        let exp = workspace_token::expiry_for(
            now,
            pod_deadline_secs(
                spec.timeout_seconds
                    .unwrap_or(self.default_step_timeout_secs),
            ),
        );
        workspace_token::mint(
            &fetch.token_secret,
            &step_token_claims(step, spec, attempt, exp),
        )
    }

    /// Adopt the step Pod a launch found already there (a re-drive, or a
    /// lost create race). A Pod this server version made carries the
    /// [`VALUE_LEDGER_LABEL`]: its Secrets are replaced with this launch's
    /// (the value ledger holds them already), and the expiring workspace
    /// token is re-minted. A Pod without the label was made by an earlier
    /// version and mounts Secrets under the old names: no Secret is written
    /// for it, so nothing this server mints reaches a Pod whose log it does
    /// not store. If none of its containers ever started (an earlier
    /// leader stopped between the Pod create and its Secret writes, so it
    /// waits on Secrets that never come), it is deleted and the launch fails
    /// to be retried, and the retry creates a labelled Pod. One that started
    /// is left as it is; its log gets a `not_stored` marker.
    async fn adopt(
        &self,
        pods: &Api<Pod>,
        pod: Pod,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<ExecHandle, ExecError> {
        let name = pod.metadata.name.clone().unwrap_or_else(|| pod_name(step));
        if has_value_ledger_label(&pod) {
            self.ensure_step_secrets(&name, &pod, step, spec).await?;
            return Ok(ExecHandle(name));
        }
        if !any_container_started(&pod) && pod.metadata.deletion_timestamp.is_none() {
            let dp = DeleteParams {
                grace_period_seconds: Some(0),
                preconditions: pod
                    .metadata
                    .uid
                    .clone()
                    .map(|uid| kube::api::Preconditions {
                        uid: Some(uid),
                        resource_version: None,
                    }),
                ..DeleteParams::default()
            };
            match pods.delete(&name, &dp).await {
                Ok(_) => {}
                Err(kube::Error::Api(ae)) if ae.code == 404 || ae.code == 409 => {}
                Err(e) => return Err(ExecError::Launch(format!("replacing pod {name}: {e}"))),
            }
        }
        if !any_container_started(&pod) {
            return Err(ExecError::Launch(format!(
                "pod {name} was made by an earlier Scarab version and never started; it is \
                 being replaced"
            )));
        }
        Ok(ExecHandle(name))
    }

    /// Whether the step Pod built without the step's `k8s_overlay` (the
    /// baseline and profiles still merged) passes a dry-run create: the
    /// API server validates it and stores nothing. `false` when it does not
    /// build or the dry run fails for any reason.
    async fn passes_without_overlay(
        &self,
        pods: &Api<Pod>,
        unplaced: Pod,
        step: &str,
        spec: &StepSpec,
    ) -> bool {
        let mut without = spec.clone();
        without.k8s_overlay = None;
        let Ok(pod) = apply_placement(unplaced, step, &without, &self.placement) else {
            return false;
        };
        let pod = with_unschedulable_grace(pod, self.unschedulable_grace_secs);
        match dry_run_create(pods, &pod).await {
            DryRun::Passes => true,
            answer => {
                tracing::info!(
                    %step,
                    ?answer,
                    "the step Pod without its k8s_overlay fails a dry-run create too"
                );
                false
            }
        }
    }

    /// Upsert the per-Pod Secret carrying a Step's forge credential (ADR-0076
    /// §9): two keys, `forge-token` and `forge-username`, mounted read-only as
    /// files on tmpfs by the kubelet. The token is never in env, a URL or
    /// argv. Owner-referenced to the Pod so it is garbage-collected with it,
    /// and deleted when the Attempt ends ([`Executor::take_forge_credential`]).
    /// A re-drive replaces it with the credential minted for that launch.
    async fn ensure_forge_token_secret(
        &self,
        pod_name: &str,
        pod: &Pod,
        spec: &StepSpec,
    ) -> Result<(), ExecError> {
        let Some(secret) = forge_token_secret(pod_name, &self.namespace, pod, spec) else {
            return Ok(());
        };
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        match secrets.create(&PostParams::default(), &secret).await {
            Ok(_) => Ok(()),
            // Exists: replace the token in place (a re-drive mints a new one).
            Err(kube::Error::Api(ae)) if ae.code == 409 => secrets
                .replace(
                    &forge_token_secret_name(pod_name),
                    &PostParams::default(),
                    &secret,
                )
                .await
                .map(|_| ())
                .map_err(|e| ExecError::Launch(format!("forge token secret: {e}"))),
            Err(e) => Err(ExecError::Launch(format!("forge token secret: {e}"))),
        }
    }

    /// Upsert the per-Pod Secret carrying a Step's own secret values
    /// (ADR-0014), mounted read-only on tmpfs at `/scarab/secrets/<name>`.
    /// Deleted when the Attempt ends, beside the forge credential
    /// ([`Executor::take_forge_credential`]), and owner-referenced to the Pod
    /// so it is garbage-collected with it if that delete is missed. A
    /// re-drive replaces it with the values resolved for that launch.
    async fn ensure_step_secrets_secret(
        &self,
        pod_name: &str,
        pod: &Pod,
        spec: &StepSpec,
    ) -> Result<(), ExecError> {
        let Some(secret) = step_secrets_secret(pod_name, &self.namespace, pod, spec) else {
            return Ok(());
        };
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        match secrets.create(&PostParams::default(), &secret).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(ae)) if ae.code == 409 => secrets
                .replace(
                    &step_secrets_secret_name(pod_name),
                    &PostParams::default(),
                    &secret,
                )
                .await
                .map(|_| ())
                .map_err(|e| ExecError::Launch(format!("step secrets: {e}"))),
            Err(e) => Err(ExecError::Launch(format!("step secrets: {e}"))),
        }
    }

    /// Upsert the per-Pod Secret carrying a `registry_auth` Step's registry
    /// dockerconfigjson (ADR-0018, amendment of 2026-11-12): mounted
    /// read-only as `DOCKER_CONFIG` (tmpfs) — the credential is never in
    /// env, argv, or the stored spec. Owner-referenced to the Pod; re-drives
    /// refresh it.
    async fn ensure_registry_secret(
        &self,
        pod_name: &str,
        pod: &Pod,
        spec: &StepSpec,
    ) -> Result<(), ExecError> {
        let Some(secret) = registry_secret(pod_name, &self.namespace, pod, spec) else {
            return Ok(());
        };
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        match secrets.create(&PostParams::default(), &secret).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(ae)) if ae.code == 409 => secrets
                .replace(
                    &registry_secret_name(pod_name),
                    &PostParams::default(),
                    &secret,
                )
                .await
                .map(|_| ())
                .map_err(|e| ExecError::Launch(format!("registry secret: {e}"))),
            Err(e) => Err(ExecError::Launch(format!("registry secret: {e}"))),
        }
    }

    /// Upsert the per-Pod Secret carrying the per-attempt OIDC token
    /// (ADR-0015): mounted read-only on tmpfs, pointed at by
    /// `SCARAB_OIDC_TOKEN_FILE`. Owner-referenced to the Pod; re-drives
    /// refresh the short-lived token.
    async fn ensure_oidc_secret(
        &self,
        pod_name: &str,
        pod: &Pod,
        spec: &StepSpec,
    ) -> Result<(), ExecError> {
        let Some(secret) = oidc_secret(pod_name, &self.namespace, pod, spec) else {
            return Ok(());
        };
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        match secrets.create(&PostParams::default(), &secret).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(ae)) if ae.code == 409 => secrets
                .replace(&oidc_secret_name(pod_name), &PostParams::default(), &secret)
                .await
                .map(|_| ())
                .map_err(|e| ExecError::Launch(format!("oidc secret: {e}"))),
            Err(e) => Err(ExecError::Launch(format!("oidc secret: {e}"))),
        }
    }

    /// Drive the workspace lifecycle for `pod` (ADR-0029/0045/0061). **One**
    /// idempotent leg now, all state derived from the Pod itself:
    ///
    /// **Snapshot (drain)** — once the step container has terminated and the
    /// egress sidecar is still holding the Pod open, exec `scarab-wsfetch
    /// drain` in that sidecar (successful steps only). The helper ingests
    /// `/workspace` WARM-first into the Depot from inside the Pod (per-file
    /// merkle dedup — unchanged blobs upload nothing), prunes to the authored
    /// `outputs:`, computes the content identity, and POSTs a **drain record**
    /// to the Depot — the rendezvous this side then reads. Classification is
    /// RECORD-FIRST: the record on the Depot is the truth, the exec's exit
    /// code only a hint for when there is no record. A success record already
    /// MEANS durable (ADR-0067 part 4: the Depot commits the drain's packs
    /// and their index rows strictly before storing it), so on one this leg
    /// patches the root onto the Pod as an annotation, harvests the artifacts
    /// of record (EVERY terminated step, whatever its exit code — a28a173),
    /// and releases the sidecar. No workspace byte crosses the control plane
    /// any more: it exchanges root hashes and a record.
    ///
    /// # The feed leg used to be here, and is gone (ADR-0061 s3-feed)
    ///
    /// It materialised every input into a control-plane tempdir, tarred it, and
    /// streamed the tar into a `busybox` doorstop over `kubectl exec`. The
    /// fetcher init container ([`WorkspaceFetch`]) does it inside the Pod now, so
    /// this function's only remaining involvement in the feed is *nothing* —
    /// there is no marker to touch and no barrier to release. Three things
    /// improved, and only one of them is speed:
    ///
    /// - bulk data no longer crosses the **API server** (structural);
    /// - the control plane no longer writes then re-reads the whole workspace
    ///   through its page cache — s2 measured that tmpdir round-trip *growing* to
    ///   ~4.7 s as the CAS leg got faster, so it had to be removed rather than
    ///   accelerated;
    /// - a **partial** tree can no longer be published on the FEED side (git-bug
    ///   `a3e7845`): a failed fetch fails the init container and the Step never
    ///   runs. The drain side had the same hole and it was NOT closed by deleting
    ///   the feed — see below.
    ///
    /// s0 priced the deleted tunnel at 4–15% of a Step boundary, so this is not
    /// sold as a performance win. It is the prerequisite for lazy materialisation,
    /// which is.
    ///
    /// The **drain** tunnel is gone too (ADR-0061 s3-drain): the third `exec`
    /// tar inside [`harvest_artifacts`](Self::harvest_artifacts) is the LAST
    /// one, kept deliberately — artifacts ride an independent store with an
    /// independent lifecycle, and moving them onto the Depot is a follow-up
    /// ticket ("artifacts ride the Depot"), not this slice. The framing
    /// machinery ([`exec_capture_stdout`](Self::exec_capture_stdout)) survives
    /// for that one caller: a `tar` cut short is a withheld verdict rather
    /// than a green Attempt over a partial artifact index.
    async fn drive_workspace(&self, pods: &Api<Pod>, pod: &Pod) -> Result<(), DriveErr> {
        let name = pod.metadata.name.clone().ok_or("pod has no name")?;
        let annotations = pod.metadata.annotations.clone().unwrap_or_default();
        // No "is this a workspace Pod?" guard here any more, and that is the
        // untangling git-bug 7f05f39 asked for. It used to be
        // `annotations.contains(ANNOTATION_WS_INPUTS)`, which conflated two
        // different questions — "is this a workspace Pod" (annotation *present*,
        // inserted even when empty) and "does it need a feed" (annotation
        // *non-empty*). The drain leg below already asks the only question that
        // matters, and asks it of the Pod's own containers rather than of an
        // annotation: a non-workspace Pod has no egress sidecar, so every branch
        // below is a no-op for it. `ANNOTATION_WS_INPUTS` is now written only
        // when there ARE inputs, and is evidence rather than control flow.

        // --- The one leg: snapshot after the step exits. --------------------
        let step_exit = step_terminated_exit(pod);
        if let Some(exit) = step_exit {
            if init_container_running(pod, WORKSPACE_EGRESS_CONTAINER) {
                let already = annotations
                    .get(ANNOTATION_WS_ROOT)
                    .is_some_and(|v| !v.is_empty());
                if exit == 0 && !already {
                    // Per-path publishing (ADR-0007): the authored `outputs:`
                    // globs ride the Pod annotation, and the annotation is the
                    // truth — the argv handed to the helper below is only the
                    // TRANSPORT of that truth, so an adopted Pod drains
                    // identically after a control-plane restart. A declared
                    // path the step did not produce is a permanent contract
                    // violation, never a narrower publish.
                    let declared: Vec<String> = annotations
                        .get(ANNOTATION_WS_OUTPUTS)
                        .map(|csv| {
                            csv.split(',')
                                .map(str::trim)
                                .filter(|p| !p.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    // Cache dirs (ADR-0065 s1) ride their own annotation the
                    // same way: the drain excludes them from the published
                    // root and reports each present dir's subtree root.
                    let cache_dirs: Vec<String> = annotations
                        .get(ANNOTATION_CACHE_DIRS)
                        .map(|csv| {
                            csv.split(',')
                                .map(str::trim)
                                .filter(|p| !p.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    // ADR-0061 s3-drain: the Depot is the drain's rendezvous —
                    // the helper ingests to it and posts its record there, and
                    // this side reads the record back. No Depot handle means
                    // the drain structurally cannot happen, and that is a
                    // deployment configuration fact, not weather: fail as
                    // Config, promptly, never as a retry loop.
                    let Some(depot) = &self.workspace_depot else {
                        return Err(DriveErr::OutputContract(
                            "workspace drain requires the workspace service (Depot): \
                             the in-Pod helper ingests /workspace to it and posts its \
                             drain record there (ADR-0061 s3-drain). Configure \
                             SCARAB_WORKSPACE_URL / SCARAB_WORKSPACE_TOKEN_SECRET."
                                .to_string(),
                        ));
                    };
                    // The fence, verbatim off the step container's env — the
                    // SAME strings the workspace token was minted with, so the
                    // record GET below asks for exactly the fence the helper's
                    // token claimed. (The Pod labels are sanitized and must
                    // not be used for this.)
                    let Some((run, step_id, attempt)) = pod_fence(pod) else {
                        return Err(DriveErr::OutputContract(
                            "workspace pod carries no fence env (SCARAB_RUN/STEP/ATTEMPT) \
                             on its step container — probable control-plane/pod skew"
                                .to_string(),
                        ));
                    };
                    // The drain itself, in-Pod (ADR-0061 s3-drain): argv in,
                    // exit code out. The helper walks /workspace where it
                    // lives, `/have`-dedups against the Depot, prunes and
                    // folds the content identity in-process, and POSTs its
                    // DrainRecord LAST — so a record's existence implies the
                    // ingest completed.
                    let t_leg = std::time::Instant::now();
                    let (exec_outcome, helper_line) =
                        self.exec_drain(pods, &name, &declared, &cache_dirs).await;
                    let exec_drain_ms = t_leg.elapsed().as_millis();
                    // RECORD-FIRST classification: the record on the Depot is
                    // the truth about what the drain did; the exec outcome is
                    // only a hint for when there is no record (an exec status
                    // frame is torn down with its container — see
                    // `exec_with_stdin` — so "the exec looked bad" must never
                    // override "the record says it worked").
                    let record = match depot.drain_record(&run, &step_id, &attempt).await {
                        Ok(record) => record,
                        Err(e) => {
                            return Err(self
                                .drain_failure(
                                    pods,
                                    &name,
                                    &annotations,
                                    format!("drain record fetch: {e}"),
                                )
                                .await)
                        }
                    };
                    let rec = match classify_drain(record.as_ref(), &exec_outcome) {
                        DrainDecision::Publish => {
                            record.as_ref().expect("Publish implies a success record")
                        }
                        // Permanent and author-fixable (ADR-0007 fail-closed):
                        // the helper's record carries the detail.
                        DrainDecision::OutputContract(detail) => {
                            return Err(DriveErr::OutputContract(detail))
                        }
                        // Permanent and operator-fixable: an image/control-plane
                        // skew (an egress image without the helper) must fail
                        // the Attempt as Config NOW — an old busybox image
                        // cannot be allowed to wedge the step to its budget.
                        DrainDecision::FatalConfig(cause) => {
                            return Err(DriveErr::OutputContract(cause))
                        }
                        DrainDecision::Transient(cause) => {
                            // With no record, the helper's own last line is
                            // the only account of why (which 422, which POST
                            // error); keep it in the cause.
                            let cause = match (&record, &helper_line) {
                                (None, Some(line)) => format!("{cause}; the helper said: {line}"),
                                _ => cause,
                            };
                            return Err(self.drain_failure(pods, &name, &annotations, cause).await);
                        }
                    };
                    // Two coordinates leave this leg (ADR-0061 s8), both now
                    // computed in-Pod and carried by the record: the published
                    // ROOT (pruned to `outputs:` when declared — the effective
                    // root is `pruned_root` else `root`, the same rule the
                    // Depot validated the record's closure against), and its
                    // content IDENTITY. When a prune happened, the UNPRUNED
                    // remainder is deliberately cache-only: warm, evictable,
                    // NOT durable evidence (ADR-0067 part 6; only the
                    // published root's closure is packed and guaranteed).
                    let published = scarab_storage::TreeHash(
                        rec.pruned_root.clone().unwrap_or_else(|| rec.root.clone()),
                    );
                    let identity: Option<String> = rec.identity.clone();
                    // There is NO flush leg any more (ADR-0067 part 4): the
                    // drain record's 200 already meant the published closure
                    // was packed durable and its index transaction committed
                    // — the Depot refuses the record otherwise — so the
                    // record read above IS the durability gate, and the
                    // annotation patch below may run immediately.
                    //
                    // Record these on the Pod BEFORE releasing the sidecar:
                    // output()/output_identity() read them durably across
                    // control-plane restarts. One patch, so a crash between
                    // them cannot leave a root whose content nobody can
                    // compare. The root annotation is the durable claim
                    // `output()` reports, and the drain record it came from
                    // was only stored after the packs landed.
                    let mut annotation_patch = serde_json::Map::new();
                    annotation_patch.insert(
                        ANNOTATION_WS_ROOT.to_string(),
                        serde_json::Value::String(published.0.clone()),
                    );
                    annotation_patch.insert(
                        ANNOTATION_WS_IDENTITY.to_string(),
                        serde_json::Value::String(identity.unwrap_or_default()),
                    );
                    // Cache saves (ADR-0065 s1): the drain's dir → subtree-
                    // root map, in the SAME patch as the root so a crash
                    // cannot record an output without its saves (or vice
                    // versa). The Depot already ledger-verified every root
                    // in this map before accepting the record.
                    if !rec.cache_roots.is_empty() {
                        if let Ok(json) = serde_json::to_string(&rec.cache_roots) {
                            annotation_patch.insert(
                                ANNOTATION_CACHE_ROOTS.to_string(),
                                serde_json::Value::String(json),
                            );
                        }
                    }
                    let patch = serde_json::json!({
                        "metadata": { "annotations": annotation_patch }
                    });
                    pods.patch(&name, &PatchParams::default(), &Patch::Merge(&patch))
                        .await
                        .map_err(|e| format!("annotate root: {e}"))?;
                    // The drain made it: whatever transient laps preceded it,
                    // the escalation clock is over — drop the in-process
                    // fallback anchor so the map only ever holds live fences.
                    self.forget_drain_anchor(&name);
                    // ws-timing v2 (ADR-0061 s3-drain). CP-side clocks:
                    // `exec_drain_ms` (the whole in-Pod helper run, wall
                    // clock) and `total_ms`. Everything else —
                    // files, tree_bytes, blobs_uploaded, bytes_uploaded,
                    // have_hits, ingest_ms, prune_ms — comes off the helper's
                    // DrainRecord, measured where the work now happens.
                    // `tar_bytes`, `tar_unpack_ms` and `walk_ms` DIED with the
                    // tunnel: there is no tar, no CP tempdir and no CP walk any
                    // more. The s1 win this line evidences is control-plane
                    // RAM — the old path buffered the entire workspace tar in
                    // a CP Vec and unpacked it into a CP tempdir per drain —
                    // not a measured latency claim.
                    tracing::info!(
                        pod = %name,
                        leg = "drain",
                        files = rec.files,
                        tree_bytes = rec.tree_bytes,
                        blobs_uploaded = rec.blobs_uploaded,
                        bytes_uploaded = rec.bytes_uploaded,
                        have_hits = rec.have_hits,
                        ingest_ms = rec.ingest_ms,
                        prune_ms = rec.prune_ms,
                        exec_drain_ms,
                        outputs = declared.len(),
                        total_ms = t_leg.elapsed().as_millis(),
                        "ws-timing"
                    );
                }
                // Harvest artifacts of record (ADR-0052): everything the
                // step wrote to /scarab/artifacts, filtered by its authored
                // globs, uploaded as plain object blobs (NOT the CAS — an
                // independent lifecycle) and indexed on the Pod annotation.
                //
                // Unlike the snapshot above this runs for EVERY terminated step,
                // whatever its exit code (a28a173). A failing step's artifacts
                // are the ones a human most wants — the JUnit XML of the suite
                // that just went red, the crash log, the screenshot — and the
                // scheduler has always had an `ExecState::Failed` harvest branch
                // waiting for them ("often THE evidence", ADR-0056). Gating this
                // on `exit == 0` made that branch dead code on k8s and threw the
                // evidence away.
                //
                // The upload is a real, already-committed effect, so its INDEX
                // must be equally durable: a harvest error is TRANSIENT, exactly
                // like the workspace snapshot above, and returns before the
                // sidecar is released. That keeps the settle barrier closed, so
                // the next poll re-harvests (idempotent: same object keys, and
                // the annotation guard makes a completed harvest once-only) and
                // the terminal verdict — Succeeded (98ea804) or the step's own
                // Failed (a28a173) — stays withheld meanwhile (see `poll`).
                // Swallowing the error instead released the barrier and reported
                // a verdict with the blobs uploaded and NOTHING indexed.
                // Retries are bounded by the engine's step-timeout backstop.
                if let Some(store) = &self.artifact_store {
                    if artifact_harvest_owed(pod, true) {
                        if let Err(e) = self
                            .harvest_artifacts(pods, pod, &name, store.as_ref())
                            .await
                        {
                            // A harvest error is EVIDENCE, never a verdict
                            // (a28a173). It is only ever `Transient` — never
                            // `OutputContract`/`InputMissing` — so it can never
                            // be reported as `Failed { class: Config | Infra }`
                            // and displace the step's own failure. The class is
                            // re-derived from the Pod's exit code on every poll,
                            // so a broken harvest can delay the report; it can
                            // never change what the step is reported to have done.
                            eprintln!(
                                "scarab-executor: artifact harvest failed for pod {name} \
                                 (step exit {exit}) — the step's own verdict is unchanged: {e}"
                            );
                            return Err(DriveErr::Transient(format!("artifact harvest: {e}")));
                        }
                    }
                }
                // Release the sidecar (idempotent): failed steps snapshot
                // nothing — their workspace is not an output (their artifacts,
                // harvested above, are).
                self.release_egress_sidecar(pods, &name).await?;
            }
        }
        Ok(())
    }

    /// Release the workspace egress sidecar: touch the marker its wait-loop —
    /// which deliberately ignores SIGTERM — is blocked on, so the container
    /// (and with it the Pod) can terminate. This is the ONE spelling of the
    /// release (ticket e10cf7e): every path that is done with a workspace Pod
    /// routes through here — `drive_workspace` after a settle, and `poll`'s
    /// terminal `OutputContract`/`EvidenceLost` arms, which bail out of
    /// `drive_workspace` BEFORE its release and used to strand the sidecar in
    /// its loop forever (Pod phase-Running, holding node resources and its
    /// emptyDir, matched by no reaper). Idempotent: touching an existing
    /// marker is a no-op, and a release that never lands leaves the sidecar
    /// running for the next poll to re-issue.
    async fn release_egress_sidecar(&self, pods: &Api<Pod>, name: &str) -> Result<(), String> {
        self.exec_with_stdin(
            pods,
            name,
            WORKSPACE_EGRESS_CONTAINER,
            &egress_release_cmd(),
            Vec::new(),
        )
        .await
    }

    /// Classify a failed Depot drain leg (ingest / prune / record) and keep the
    /// escalation clock (ADR-0064 / ticket 4cf03d7). The decision itself is
    /// the pure [`drain_failure_verdict`]; this wrapper supplies its inputs —
    /// reading, and on the FIRST failure recording, the
    /// [`ANNOTATION_WS_DRAIN_FIRST_FAILURE`] anchor on the Pod (durable across
    /// control-plane restarts, so the outage clock neither resets nor is
    /// lost).
    ///
    /// ONLY these drain legs route here. Artifact-harvest failures keep their
    /// plain-`Transient` loop: an artifact-store blip must never escalate a
    /// step whose evidence IS durable into `EvidenceLost`.
    ///
    /// On a drain that eventually succeeds, the annotation is simply left
    /// behind: the root annotation gates re-entry to the drain leg, so no
    /// later poll ever consults the anchor again — stale-but-inert, and no
    /// cleanup patch is owed. (The IN-MEMORY fallback anchor, by contrast, IS
    /// cleaned up on success — see the end of the drain leg — because nothing
    /// garbage-collects process memory with the Pod.)
    async fn drain_failure(
        &self,
        pods: &Api<Pod>,
        name: &str,
        annotations: &std::collections::BTreeMap<String, String>,
        cause: String,
    ) -> DriveErr {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        // The annotation anchor comes FIRST (durable with the Pod across
        // control-plane restarts — authoritative whenever it is readable /
        // writable). Idempotent write, only if absent: a later failed drive
        // must observe the ORIGINAL clock, never restart it.
        let annotation_anchor: Result<i64, String> = match annotations
            .get(ANNOTATION_WS_DRAIN_FIRST_FAILURE)
            .and_then(|v| v.parse::<i64>().ok())
        {
            Some(first) => Ok(first),
            None => {
                let patch = serde_json::json!({
                    "metadata": { "annotations": {
                        ANNOTATION_WS_DRAIN_FIRST_FAILURE: now_ms.to_string(),
                    } }
                });
                match pods
                    .patch(name, &PatchParams::default(), &Patch::Merge(&patch))
                    .await
                {
                    Ok(_) => Ok(now_ms),
                    // The anchor could be neither read (absent) nor written.
                    // One blip here is the same API-server weather as the
                    // drain failure itself and must not panic or force a
                    // premature verdict — but if this write fails on EVERY
                    // poll (revoked patch RBAC, broken admission webhook),
                    // "retry the write next poll" means the anchor NEVER
                    // exists and the verdict stays Transient until the
                    // step-budget timeout — the 4cf03d7 disguise. So the
                    // clock falls back to the in-process anchor below.
                    Err(e) => Err(e.to_string()),
                }
            }
        };
        let (first, anchor_err) = {
            let mut anchors = self
                .ws_drain_fallback_anchors
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            select_drain_anchor(annotation_anchor, &mut anchors, name, now_ms)
        };
        if let Some(e) = &anchor_err {
            eprintln!(
                "scarab-executor: could not record drain first-failure on pod \
                 {name} (using in-process fallback clock): {e}"
            );
        }
        match drain_failure_verdict(Some(first), now_ms) {
            DrainVerdict::Transient => DriveErr::Transient(cause),
            DrainVerdict::EvidenceLost => {
                self.forget_drain_anchor(name);
                DriveErr::EvidenceLost {
                    cause: evidence_lost_cause(cause, anchor_err),
                }
            }
        }
    }

    /// Drop the in-process fallback anchor for a fence (keyed by its Pod
    /// name): called when its drain succeeds or its Attempt escalates to
    /// [`DriveErr::EvidenceLost`] — the two ways a fence's escalation clock
    /// ends. (An `OutputContract` exit can strand an entry; the 2×-window
    /// prune in [`select_drain_anchor`] mops those up — it runs on EVERY
    /// `drain_failure`, the annotation path included, so strays are collected
    /// even after RBAC heals and fallback inserts stop.)
    fn forget_drain_anchor(&self, name: &str) {
        self.ws_drain_fallback_anchors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(name);
    }

    /// Tar `/scarab/artifacts` out of the egress container, filter by the
    /// step's authored globs, upload each file as `artifacts/{run}/{name}`,
    /// and record the metadata on the Pod (ADR-0052).
    async fn harvest_artifacts(
        &self,
        pods: &Api<Pod>,
        pod: &Pod,
        name: &str,
        store: &dyn scarab_storage::ObjectStore,
    ) -> Result<(), String> {
        let run = pod
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get("scarab.io/run"))
            .cloned()
            .unwrap_or_default();
        let globs: Vec<String> = pod
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(ANNOTATION_ARTIFACT_GLOBS))
            .and_then(|v| serde_json::from_str(v).ok())
            .unwrap_or_default();
        // ADR-0061 s3-drain: this is the LAST `exec` tar tunnel, kept on
        // purpose. The workspace drain rides the Depot now, but artifacts are
        // an independent store with an independent lifecycle, so their tunnel
        // (and the sentinel framing that keeps it honest) survives for THIS
        // caller only — it runs against the wsfetch-image egress container,
        // whose Dockerfile guarantees `sh`/`tar` for exactly this exec.
        // Follow-up ticket: "artifacts ride the Depot", at which point this
        // exec, `unpack_dir` and the framing machinery go together.
        let t_leg = std::time::Instant::now();
        // `|| true` used to swallow tar's exit status here — it existed for the
        // "no artifacts directory" case, and paid for it by making a tar that died
        // mid-stream indistinguishable from one that had nothing to say. The
        // absent-directory case is now asked explicitly, so the failure of a tar
        // that DID run propagates (git-bug `a3e7845`); an `if` with no `else` exits
        // 0, so the sentinel still lands when there is nothing to harvest.
        let out = self
            .exec_capture_stdout(
                pods,
                name,
                WORKSPACE_EGRESS_CONTAINER,
                &format!(
                    "if [ -d {ARTIFACTS_MOUNT_PATH} ]; \
                     then tar -cf - -C {ARTIFACTS_MOUNT_PATH} . 2>/dev/null; fi"
                ),
            )
            .await?;
        let exec_drain_ms = t_leg.elapsed().as_millis();
        let drain_tar_bytes = out.len() as u64;
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        if !out.is_empty() {
            // …and the unpack error propagates too. It was `let _ =`, whose comment
            // ("an empty dir tars to nothing") describes a case the `is_empty`
            // guard above already handles — so the discard only ever hid a real
            // corrupt/truncated archive, and hid it in the leg that indexes a
            // failed step's ONLY evidence. A harvest error is transient by
            // construction (see the call site), so propagating it delays the
            // verdict; discarding it published an empty index as the truth.
            unpack_dir(&out, tmp.path())?;
        }

        let t_upload = std::time::Instant::now();
        let mut uploaded_bytes: u64 = 0;
        let mut metas: Vec<scarab_engine::ArtifactMeta> = Vec::new();
        let mut stack = vec![tmp.path().to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = std::fs::read_dir(&dir).map_err(|e| e.to_string())?;
            for entry in entries {
                let entry = entry.map_err(|e| e.to_string())?;
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path
                    .strip_prefix(tmp.path())
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .into_owned();
                if !globs.is_empty() && !globs.iter().any(|g| glob_match(g, &rel)) {
                    continue;
                }
                // An unreadable entry (a broken symlink the step left behind) is
                // PERMANENT and this file's problem alone: skip it loudly rather
                // than fail the whole harvest, which — now that a harvest error
                // holds the settle barrier — would wedge the step until its
                // timeout over one junk file. Nothing was uploaded for it, so
                // the uploaded-implies-indexed invariant is untouched.
                let bytes = match std::fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        eprintln!("scarab-executor: skipping unreadable artifact {rel}: {e}");
                        continue;
                    }
                };
                let key = format!("artifacts/{run}/{rel}");
                store
                    .put(&key, bytes.clone())
                    .await
                    .map_err(|e| e.to_string())?;
                uploaded_bytes += bytes.len() as u64;
                metas.push(scarab_engine::ArtifactMeta {
                    name: rel.clone(),
                    size: bytes.len() as u64,
                    content_type: content_type_of(&rel).to_string(),
                    object_key: key,
                });
            }
        }
        let store_upload_ms = t_upload.elapsed().as_millis();
        metas.sort_by(|a, b| a.name.cmp(&b.name));

        // Record BEFORE the sidecar releases — artifacts() reads it durably.
        let patch = serde_json::json!({
            "metadata": { "annotations": {
                ANNOTATION_ARTIFACTS: serde_json::to_string(&metas).unwrap_or_default()
            } }
        });
        pods.patch(name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
            .map_err(|e| format!("annotate artifacts: {e}"))?;
        tracing::info!(
            pod = %name,
            leg = "artifacts",
            files = metas.len(),
            tar_bytes = drain_tar_bytes,
            uploaded_bytes,
            exec_drain_ms,
            store_upload_ms,
            total_ms = t_leg.elapsed().as_millis(),
            "ws-timing"
        );
        Ok(())
    }

    /// Run `sh -c cmd` in `container`, streaming `stdin_bytes` to it.
    async fn exec_with_stdin(
        &self,
        pods: &Api<Pod>,
        pod: &str,
        container: &str,
        cmd: &str,
        stdin_bytes: Vec<u8>,
    ) -> Result<(), String> {
        // No read timeout: the command can run quietly for minutes.
        let pods = &self.stream_pods_or(pods);
        use tokio::io::AsyncWriteExt;
        let params = AttachParams::default()
            .container(container)
            .stdin(true)
            .stdout(true)
            .stderr(true);
        let mut proc = pods
            .exec(pod, ["sh", "-c", cmd], &params)
            .await
            .map_err(|e| format!("exec in {container}: {e}"))?;
        if let Some(mut stdin) = proc.stdin() {
            stdin
                .write_all(&stdin_bytes)
                .await
                .map_err(|e| e.to_string())?;
            stdin.shutdown().await.ok();
            drop(stdin);
        }
        // Best-effort join, but no longer SILENT. When this exec's command releases
        // a wait-loop (touching a marker), the container exits immediately and the
        // exec's status frame is torn down with it — a benign race, so an error
        // here must not be a verdict. What makes tolerating it safe is that this
        // call carries no DATA: its whole effect is one `touch`, the state machine
        // is derived from the Pod, and a release that did not happen leaves the
        // egress container running so the next poll re-issues it. That is the
        // opposite of `exec_capture_stdout`, whose bytes ARE the evidence and which
        // therefore fails closed (git-bug `a3e7845`).
        //
        // It is logged because "tolerated" and "invisible" are different things: a
        // release failing every poll until the step times out used to leave no
        // trace at all naming this exec.
        if let Err(e) = proc.join().await {
            tracing::debug!(
                pod = %pod,
                container = %container,
                "exec join failed after a control command; the Pod-derived state \
                 machine will re-issue it on the next poll: {e}"
            );
        }
        Ok(())
    }

    /// Run `sh -c cmd` in `container` and capture its stdout **only if the
    /// capture is provably complete** (git-bug `a3e7845`).
    ///
    /// Since ADR-0061 s3-drain this framing survives for **artifacts only**:
    /// [`harvest_artifacts`](Self::harvest_artifacts) is the one remaining
    /// caller (the workspace drain rides the Depot via `scarab-wsfetch drain`
    /// and a DrainRecord). It goes when artifacts ride the Depot too — a
    /// follow-up ticket, not this slice.
    ///
    /// # Why this is not "read the stream and trust it"
    ///
    /// The caller hands the bytes straight to [`unpack_dir`] and indexes the
    /// result as a Step's artifacts of record. A
    /// `tar` that dies partway — the egress container OOM-killed, node pressure,
    /// `SIGPIPE` at a 512-byte record boundary — produces a stdout stream that is
    /// **truncated but not an error**: `tar::Archive::unpack` treats a short read
    /// as end-of-archive and unpacks a *partial tree*, `Cas::ingest` hashes it
    /// happily, and the Attempt goes green claiming a snapshot that is missing
    /// files. That is silent data loss, and the class of thing CONTEXT.md §2 says
    /// this product may not do. The tolerance for a transient `workspace: broken
    /// pipe` in the kind tier (~1-in-9, git-bug `a0b42ad`) is the evidence that
    /// the trigger is real and not theoretical.
    ///
    /// # Two guards, and why neither alone is enough
    ///
    /// 1. **The remote command's exit status.** `AttachedProcess::join()` reports
    ///    only websocket/task failures — the remote `Status` frame arrives on a
    ///    separate channel that only [`kube::api::AttachedProcess::take_status`]
    ///    can see, so the previous code could not have noticed a `tar` that
    ///    exited non-zero. Note `take_status` MUST be called before `join`, which
    ///    drops the receiver.
    /// 2. **A sentinel appended to the stream itself.** `cmd && printf SENTINEL`
    ///    means the sentinel is on stdout *after* the payload, and only if the
    ///    command succeeded. So a stream missing its sentinel is truncated (or
    ///    the command failed) — detectable even when the status frame is lost,
    ///    which is exactly the case the status check cannot cover. The nonce makes
    ///    it unforgeable by the captured content and unmistakable for a leftover
    ///    from an earlier exec.
    ///
    /// It **fails closed**: no complete capture, no `Ok`. The callers turn that
    /// into `DriveErr::Transient`, which holds the egress barrier shut, withholds
    /// the verdict, and re-drains on the next poll — a delayed verdict instead of
    /// a wrong one.
    async fn exec_capture_stdout(
        &self,
        pods: &Api<Pod>,
        pod: &str,
        container: &str,
        cmd: &str,
    ) -> Result<Vec<u8>, String> {
        // No read timeout: the command can run quietly for minutes.
        let pods = &self.stream_pods_or(pods);
        use tokio::io::AsyncReadExt as _;
        let sentinel = stream_sentinel();
        let framed = framed_command(cmd, &sentinel);
        let params = AttachParams::default()
            .container(container)
            .stdout(true)
            .stderr(false);
        let mut proc = pods
            .exec(pod, ["sh", "-c", framed.as_str()], &params)
            .await
            .map_err(|e| format!("exec in {container}: {e}"))?;
        // Before `join`, which takes the status receiver away.
        let status = proc.take_status();
        let mut out = Vec::new();
        if let Some(mut stdout) = proc.stdout() {
            stdout
                .read_to_end(&mut out)
                .await
                .map_err(|e| e.to_string())?;
        }
        proc.join().await.map_err(|e| format!("exec join: {e}"))?;

        // Guard 1. A `Failure` status is decisive; an ABSENT status is not, because
        // the frame can legitimately be torn down with the container (see
        // `exec_with_stdin`) — and the sentinel below already proves completeness
        // on its own, so refusing on a missing frame would only add false reds.
        let status = match status {
            Some(fut) => fut.await,
            None => None,
        };
        if let Some(s) = &status {
            if s.status.as_deref() != Some("Success") {
                return Err(format!(
                    "exec in {container} reported failure: status={:?} reason={:?} message={:?}",
                    s.status, s.reason, s.message
                ));
            }
        }
        // Guard 2. The sentinel, which is the one that catches a stream cut short.
        strip_stream_sentinel(out, &sentinel).map_err(|e| {
            format!(
                "{e} (container {container}, remote status {:?}) — refusing to unpack a stream \
                 whose completeness cannot be established (git-bug a3e7845)",
                status.as_ref().map(|s| s.status.clone())
            )
        })
    }

    /// Exec `scarab-wsfetch drain` in the egress helper container (ADR-0061
    /// s3-drain) and report what could be OBSERVED of it — never a verdict.
    ///
    /// Argv, not `sh -c`: the helper is the container's own binary and the
    /// globs need no shell (and must not meet one — a glob is data). The argv
    /// is transport only; the authoritative globs live on
    /// [`ANNOTATION_WS_OUTPUTS`] and the caller sourced them from there.
    ///
    /// The Depot URL and token file are NOT passed here: they ride the egress
    /// container's env (`SCARAB_WORKSPACE_URL` / `SCARAB_WORKSPACE_TOKEN_FILE`),
    /// the same pair the fetch mode reads, set in [`build_pod`].
    ///
    /// This deliberately does NOT use the sentinel framing of
    /// [`exec_capture_stdout`](Self::exec_capture_stdout): no payload crosses
    /// this exec. The truth about the drain is the DrainRecord on the Depot;
    /// the caller classifies RECORD-FIRST and uses this outcome only as a hint
    /// when there is no record. The second value is the helper's last output
    /// line ([`helper_last_line`]), for the cause when there is no record.
    async fn exec_drain(
        &self,
        pods: &Api<Pod>,
        pod: &str,
        output_globs: &[String],
        cache_dirs: &[String],
    ) -> (DrainExecOutcome, Option<String>) {
        // No read timeout: the command can run quietly for minutes.
        let pods = &self.stream_pods_or(pods);
        use tokio::io::AsyncReadExt as _;
        let mut cmd: Vec<String> = vec![
            "scarab-wsfetch".to_string(),
            "drain".to_string(),
            "--workspace".to_string(),
            WORKSPACE_MOUNT_PATH.to_string(),
        ];
        for glob in output_globs {
            cmd.push("--outputs".to_string());
            cmd.push(glob.clone());
        }
        // Cache dirs (ADR-0065 s1): excluded from the published root and
        // reported as saves. Sourced from the Pod annotation, like the
        // outputs — the argv is only the transport of that truth.
        for dir in cache_dirs {
            cmd.push("--cache-dirs".to_string());
            cmd.push(dir.clone());
        }
        let params = AttachParams::default()
            .container(WORKSPACE_EGRESS_CONTAINER)
            .stdout(true)
            .stderr(true);
        let mut proc = match pods.exec(pod, cmd, &params).await {
            Ok(proc) => proc,
            // The exec never started (container restarting, apiserver blip):
            // nothing ran, so nothing permanent can be concluded.
            Err(e) => return (DrainExecOutcome::StartFailed(e.to_string()), None),
        };
        // Before `join`, which takes the status receiver away.
        let status = proc.take_status();
        // Read stderr to EOF, then stdout — sequential, NOT concurrent. That
        // is sufficient here because the helper's output is a few log lines
        // (its payload goes to the Depot, not this exec), nowhere near enough
        // to fill the exec channel's buffering while the other stream is
        // still open; if it ever grows chatty, these two reads must
        // interleave (join!) or the helper could block on a full pipe. The
        // stderr tail is kept because it is the only human-readable clue when
        // there is no record to read.
        let mut stderr_buf = Vec::new();
        if let Some(mut stderr) = proc.stderr() {
            let _ = stderr.read_to_end(&mut stderr_buf).await;
        }
        let mut stdout_buf = Vec::new();
        if let Some(mut stdout) = proc.stdout() {
            let _ = stdout.read_to_end(&mut stdout_buf).await;
        }
        let line = helper_last_line(&stderr_buf, &stdout_buf);
        if let Err(e) = proc.join().await {
            return (
                DrainExecOutcome::StatusLost(format!("exec join: {e}")),
                line,
            );
        }
        let status = match status {
            Some(fut) => fut.await,
            None => None,
        };
        let Some(status) = status else {
            // The frame can legitimately be torn down with the container (see
            // `exec_with_stdin`) — the record decides; absent one this is
            // indeterminate, never fatal.
            return (
                DrainExecOutcome::StatusLost("no status frame".to_string()),
                line,
            );
        };
        if status.status.as_deref() == Some("Success") {
            return (DrainExecOutcome::Exit(0), line);
        }
        if let Some(code) = exec_status_exit_code(&status) {
            return (DrainExecOutcome::Exit(code), line);
        }
        (
            DrainExecOutcome::Failure(format!(
                "reason={:?} message={:?} stderr_tail={:?}",
                status.reason,
                status.message,
                tail_str(&stderr_buf, 512),
            )),
            line,
        )
    }
}

/// The exit code inside a k8s exec `Status` frame, when it carries one: a
/// `Failure` with reason `NonZeroExitCode` records it as a `StatusCause` with
/// reason `ExitCode` and the code in `message`.
fn exec_status_exit_code(
    status: &k8s_openapi::apimachinery::pkg::apis::meta::v1::Status,
) -> Option<i32> {
    status
        .details
        .as_ref()?
        .causes
        .as_ref()?
        .iter()
        .find(|c| c.reason.as_deref() == Some("ExitCode"))
        .and_then(|c| c.message.as_deref())
        .and_then(|m| m.trim().parse().ok())
}

/// The last `max` bytes of a stream, lossily decoded — a diagnostic tail.
/// The drain helper's last non-empty output line, stderr first (where
/// `scarab-wsfetch drain` writes why it exits 12), else stdout, at most
/// [`HELPER_LINE_MAX`] characters. `None` when it printed nothing.
fn helper_last_line(stderr: &[u8], stdout: &[u8]) -> Option<String> {
    let last = |b: &[u8]| {
        String::from_utf8_lossy(b)
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_string)
    };
    let line = last(stderr).or_else(|| last(stdout))?;
    if line.chars().count() <= HELPER_LINE_MAX {
        return Some(line);
    }
    Some(line.chars().take(HELPER_LINE_MAX).collect::<String>() + "…")
}

/// How much of the helper's line a drain cause carries.
const HELPER_LINE_MAX: usize = 400;

fn tail_str(bytes: &[u8], max: usize) -> String {
    let start = bytes.len().saturating_sub(max);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

/// A per-exec end-of-stream sentinel for [`framed_command`].
///
/// Unique per call — wall clock plus a process-wide counter — so it can be
/// neither forged by the captured bytes nor confused with an earlier exec's.
/// It is a framing marker, not a secret; unguessability is not the property
/// being bought, uniqueness is.
fn stream_sentinel() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("__scarab-eos-{nanos:x}-{seq:x}__")
}

/// Wrap `cmd` so its stdout is terminated by `sentinel` **only on success**.
///
/// `&&` is the whole mechanism: if `cmd` fails or is killed, `printf` never runs
/// and the stream has no sentinel. Trailing bytes after a tar archive are
/// harmless — a tar reader stops at the two zero blocks — but they are stripped
/// anyway by [`strip_stream_sentinel`] before anything unpacks the payload.
fn framed_command(cmd: &str, sentinel: &str) -> String {
    format!("{cmd} && printf '%s' '{sentinel}'")
}

/// Verify `out` ends with `sentinel` and return the payload without it.
///
/// The inverse of [`framed_command`], and the truncation detector: a payload that
/// does not end in its own sentinel was cut short (or its command failed), and
/// must never reach [`unpack_dir`].
fn strip_stream_sentinel(mut out: Vec<u8>, sentinel: &str) -> Result<Vec<u8>, String> {
    let marker = sentinel.as_bytes();
    if !out.ends_with(marker) {
        return Err(format!(
            "captured stream is incomplete: {} bytes, no end-of-stream sentinel",
            out.len()
        ));
    }
    out.truncate(out.len() - marker.len());
    Ok(out)
}

/// Minimal artifact glob (ADR-0052): `*` matches any run of characters
/// (including `/`); everything else is literal. Enough for `dist/*`,
/// `*.tar.gz`, `coverage/*.html`.
fn glob_match(pattern: &str, name: &str) -> bool {
    fn inner(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => inner(&p[1..], n) || (!n.is_empty() && inner(p, &n[1..])),
            (Some(pc), Some(nc)) if pc == nc => inner(&p[1..], &n[1..]),
            _ => false,
        }
    }
    inner(pattern.as_bytes(), name.as_bytes())
}

/// A pragmatic content type from the artifact's extension.
fn content_type_of(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or_default() {
        "html" | "htm" => "text/html",
        "txt" | "log" => "text/plain",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "gz" | "tgz" => "application/gzip",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        _ => "application/octet-stream",
    }
}

/// The per-Pod Secret carrying a Step's forge credential (owner-referenced to
/// the Pod, so it is garbage-collected with it).
fn forge_token_secret_name(pod_name: &str) -> String {
    format!("{pod_name}-v-token")
}

/// The label this version stamps on every step and shared-service Pod it
/// creates. Only a server that writes the unit's value ledger before any of
/// its Secrets sets it, and Scarab's per-Pod Secrets of a labelled Pod carry
/// the `-v-` names, which only such a server writes (an operator's placement
/// profile may mount Secrets of its own; their values are the operator's):
/// the log of a labelled Pod is redacted with a complete value set. A Pod
/// without it is not read.
pub const VALUE_LEDGER_LABEL: &str = "scarab.io/value-ledger";

/// Whether `pod` carries [`VALUE_LEDGER_LABEL`] `"1"`.
pub fn has_value_ledger_label(pod: &Pod) -> bool {
    pod.metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(VALUE_LEDGER_LABEL))
        .is_some_and(|v| v == "1")
}

/// Whether any container of `pod`, init and sidecar containers included,
/// has ever started.
fn any_container_started(pod: &Pod) -> bool {
    let Some(status) = &pod.status else {
        return false;
    };
    status
        .container_statuses
        .iter()
        .flatten()
        .chain(status.init_container_statuses.iter().flatten())
        .any(|c| {
            c.restart_count > 0
                || c.state
                    .as_ref()
                    .is_some_and(|s| s.running.is_some() || s.terminated.is_some())
                || c.last_state
                    .as_ref()
                    .is_some_and(|s| s.terminated.is_some())
        })
}

/// The state of `container`'s log source in `pod` (see
/// [`Executor::log_source_state`]). A `restartable` container (a native
/// sidecar, a shared service: `restartPolicy: Always`) has ended for good
/// only when the Pod is being deleted or has a terminal phase, or (a
/// sidecar) when the step container has terminated; otherwise a terminated
/// one is `Restarting`.
fn container_log_state(pod: &Pod, container: &str, restartable: bool) -> LogSourceState {
    let status = pod.status.as_ref();
    let find = |name: &str| {
        status.and_then(|s| {
            s.container_statuses
                .iter()
                .flatten()
                .chain(s.init_container_statuses.iter().flatten())
                .find(|c| c.name == name)
        })
    };
    let Some(cs) = find(container) else {
        return LogSourceState::Running { container_id: None };
    };
    let id = cs.container_id.clone();
    let terminated = cs.state.as_ref().and_then(|s| s.terminated.as_ref());
    let Some(t) = terminated else {
        if cs.state.as_ref().is_some_and(|s| s.waiting.is_some()) && cs.restart_count > 0 {
            return LogSourceState::Restarting;
        }
        return LogSourceState::Running { container_id: id };
    };
    let finished_at = scarab_engine::Timestamp(
        t.finished_at
            .as_ref()
            .map(|f| f.0.as_millisecond())
            .unwrap_or(0),
    );
    if restartable {
        let phase = status.and_then(|s| s.phase.as_deref()).unwrap_or("");
        let pod_ending =
            pod.metadata.deletion_timestamp.is_some() || matches!(phase, "Succeeded" | "Failed");
        let step_ended = find(STEP_CONTAINER)
            .is_some_and(|c| c.state.as_ref().is_some_and(|s| s.terminated.is_some()));
        if !(pod_ending || step_ended) {
            return LogSourceState::Restarting;
        }
    }
    LogSourceState::Ended {
        finished_at,
        container_id: t.container_id.clone().or(id),
    }
}

/// Every per-Pod Secret name a unit's credentials may be stored under: the
/// names this version writes, and the names an earlier version wrote.
fn unit_secret_names(pod_name: &str) -> Vec<String> {
    let mut names: Vec<String> = ["secrets", "registry", "token", "oidc"]
        .iter()
        .flat_map(|s| [format!("{pod_name}-v-{s}"), format!("{pod_name}-{s}")])
        .collect();
    names.sort();
    names
}

/// Annotations on the forge-token Secret: the repository the credential is
/// for, and whether the forge minted it. Annotations, not data keys, so
/// they are not mounted into the Step. Whichever control plane sees the
/// Attempt end reads them back to revoke a minted token (ADR-0076 §9).
const ANNOTATION_FORGE_OWNER: &str = "scarab.io/forge-repo-owner";
const ANNOTATION_FORGE_NAME: &str = "scarab.io/forge-repo-name";
const ANNOTATION_FORGE_MINTED: &str = "scarab.io/forge-token-minted";

/// The forge-token Secret for `spec`'s credential, or `None` when the
/// launch carries none.
fn forge_token_secret(
    pod_name: &str,
    namespace: &str,
    pod: &Pod,
    spec: &StepSpec,
) -> Option<k8s_openapi::api::core::v1::Secret> {
    let config = spec.forge_token.as_ref()?;
    let cred = config.credential.as_ref()?;
    Some(k8s_openapi::api::core::v1::Secret {
        metadata: ObjectMeta {
            name: Some(forge_token_secret_name(pod_name)),
            namespace: Some(namespace.to_string()),
            annotations: Some(std::collections::BTreeMap::from([
                (ANNOTATION_FORGE_OWNER.to_string(), config.owner.clone()),
                (ANNOTATION_FORGE_NAME.to_string(), config.name.clone()),
                (ANNOTATION_FORGE_MINTED.to_string(), cred.minted.to_string()),
            ])),
            owner_references: pod.metadata.uid.clone().map(|uid| {
                vec![
                    k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
                        api_version: "v1".into(),
                        kind: "Pod".into(),
                        name: pod_name.to_string(),
                        uid,
                        ..Default::default()
                    },
                ]
            }),
            ..Default::default()
        },
        string_data: Some(std::collections::BTreeMap::from([
            (FORGE_TOKEN_KEY.to_string(), cred.token.clone()),
            (FORGE_USERNAME_KEY.to_string(), cred.username.clone()),
        ])),
        ..Default::default()
    })
}

/// Is the named (init) container currently in a `running` state?
/// Why a `drive_workspace` call failed. `Transient` is the default (a store
/// blip, an exec hiccup): `poll` surfaces it as an error and re-drives.
/// `From<String>`/`From<&str>` keep every `?` inside `drive_workspace` — which
/// all yield string errors — compiling unchanged.
///
/// There used to be an `InputMissing` variant for "a CAS input this step needs is
/// gone". It is gone with the feed leg (ADR-0061 s3-feed): the *fetcher* is the
/// thing that now discovers a missing snapshot, from inside the Pod, and it
/// reports it by exiting non-zero. `pod_state` classifies that as
/// `Infra { never_started: true }` — deliberately the identical verdict this
/// variant produced, so nothing downstream of the executor changed.
enum DriveErr {
    Transient(String),
    /// A declared `outputs:` path was not produced (or is not a legal
    /// workspace-relative path) — permanent and author-fixable, so it fails the
    /// step with a developer verdict instead of retrying (ADR-0007 fail-closed).
    OutputContract(String),
    /// The step ran (and exited 0), but its evidence could not be made durable
    /// (ticket 4cf03d7): the drain kept failing past
    /// [`WS_DRAIN_ESCALATION_MS`]. The workspace lives
    /// on the Pod's emptyDir and the Depot cannot take it, so there is nothing
    /// left to wait for — `poll` fails the Attempt as
    /// `Infra { never_started: false }` WITH this cause, through the normal
    /// Failed path (author-gated `retry:` applies), never as a step-budget
    /// timeout.
    EvidenceLost {
        cause: String,
    },
}

impl std::fmt::Display for DriveErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriveErr::Transient(s)
            | DriveErr::OutputContract(s)
            | DriveErr::EvidenceLost { cause: s } => f.write_str(s),
        }
    }
}

/// What a failed drain leg (ingest / prune / record against the Depot) means
/// for the Attempt right now — pure over `(first_failure_ms, now_ms)`, so
/// tests construct the interleaving instead of scheduling it.
///
/// Every drain-leg failure is transient (ingest/transport errors, error
/// records) and re-driven next poll — but bounded by TIME, not by count,
/// anchored on the [`ANNOTATION_WS_DRAIN_FIRST_FAILURE`] the caller records
/// at the first failure: past [`WS_DRAIN_ESCALATION_MS`] the verdict is
/// `EvidenceLost` carrying the LAST cause. Time, not count, because poll
/// cadence is an operator tunable — a count would make the escalation window
/// drift with config, and the 4cf03d7 ruling is about wall-clock promptness.
/// (The immediate-escalation arm died with the flush RPC: ADR-0067 part 4
/// left no Depot answer that means "this can never become durable as-is".)
#[derive(Debug, PartialEq, Eq)]
enum DrainVerdict {
    /// Re-drive next poll (and record the first-failure annotation if absent).
    Transient,
    /// Fail the Attempt now, with the last cause.
    EvidenceLost,
}

fn drain_failure_verdict(first_failure_ms: Option<i64>, now_ms: i64) -> DrainVerdict {
    match first_failure_ms {
        Some(first) if now_ms.saturating_sub(first) > WS_DRAIN_ESCALATION_MS => {
            DrainVerdict::EvidenceLost
        }
        _ => DrainVerdict::Transient,
    }
}

/// Pick the `first_failure_ms` anchor for [`drain_failure_verdict`] (ticket
/// 66c93be) — pure over the annotation outcome and the fallback map, so the
/// anchor SELECTION is testable without a Pod, and the verdict function above
/// stays byte-identical (the fallback only changes how its input is obtained).
///
/// `annotation_anchor` is the durable Pod-annotation path's outcome:
/// - `Ok(ms)` — the annotation was read, or its if-absent write just landed.
///   The annotation is authoritative: it is used verbatim, and the fallback
///   map is neither seeded nor consulted (a stale entry from an earlier RBAC
///   outage is never promoted over the durable clock — the stray prune below
///   is the ONLY way this arm touches the map).
/// - `Err(patch error)` — the annotation could be neither read nor written.
///   The clock falls back to the in-process map: insert-if-absent with
///   `now_ms` (a later failed poll must observe the ORIGINAL fallback clock,
///   never restart it), and the patch error is returned so an escalation via
///   this path can name BOTH failures in its cause.
///
/// Tradeoff, accepted: the map is process memory, so a control-plane restart
/// resets the fallback clock — which can only DELAY escalation, never
/// fabricate it. Strictly better than the pre-fix behavior (never escalating
/// at all when the annotation write fails every poll).
///
/// Unbounded-growth cap: on EVERY invocation — annotation path included —
/// entries OTHER than the current key older than 2× [`WS_DRAIN_ESCALATION_MS`]
/// are pruned. Live clocks escalate (and are removed) within 1× the window,
/// so anything past 2× is a stray from a path that never reached success or
/// escalation. Pruning used to run only on a fallback INSERT, but once RBAC
/// heals no insert ever happens again, so a stray seeded during the outage
/// survived for the process lifetime; a cheap map sweep under the same lock
/// closes that. The current key's own seed is NEVER pruned, however old — its
/// clock may legally be past the window at the moment it is read.
fn select_drain_anchor(
    annotation_anchor: Result<i64, String>,
    fallback: &mut std::collections::HashMap<String, i64>,
    key: &str,
    now_ms: i64,
) -> (i64, Option<String>) {
    fallback.retain(|k, t| k == key || now_ms.saturating_sub(*t) <= 2 * WS_DRAIN_ESCALATION_MS);
    match annotation_anchor {
        Ok(first) => (first, None),
        Err(patch_err) => {
            let first = *fallback.entry(key.to_string()).or_insert(now_ms);
            (first, Some(patch_err))
        }
    }
}

/// The cause an escalated [`DriveErr::EvidenceLost`] carries. When the
/// escalation ran on the in-process fallback clock, the durable anchor was
/// ALSO failing the whole time — and that second failure is evidence the
/// operator needs (it points at RBAC / admission, not the Depot alone), so
/// the cause must name both.
fn evidence_lost_cause(cause: String, anchor_err: Option<String>) -> String {
    match anchor_err {
        Some(e) => {
            format!("{cause} — and the failure anchor could not be recorded on the Pod: {e}")
        }
        None => cause,
    }
}

// `DrainCas` lived here: the control-plane twin of the Depot's drain split
// (writes warm via the client, reads through the tiered pair), which
// `ingest`/`prune_tree`/`content_identity` ran over during a drain. It is
// deleted with the CP-side drain (ADR-0061 s3-drain): the helper does that
// split in-Pod against the Depot directly, and nothing else in this crate
// ever wrote through it.

/// What the control plane could OBSERVE of the `scarab-wsfetch drain` exec —
/// deliberately not a verdict. The verdict is [`classify_drain`]'s, and it is
/// RECORD-FIRST: this outcome only matters when the Depot holds no record.
#[derive(Debug, PartialEq, Eq)]
enum DrainExecOutcome {
    /// The exec ran and its status frame carried an exit code (0 = the frame
    /// said `Success`).
    Exit(i32),
    /// The exec ran but its status frame carried no parsable exit code — the
    /// failure message is kept verbatim (it is where the CRI puts
    /// "executable file not found").
    Failure(String),
    /// The exec completed but the status frame was lost — a benign teardown
    /// race (see `exec_with_stdin`), indeterminate on its own.
    StatusLost(String),
    /// The exec never started (container restarting, apiserver blip).
    StartFailed(String),
}

/// `scarab-wsfetch drain`'s exit-code contract (the helper's side of ADR-0061
/// s3-drain). These are HINTS: the record is the truth, and each code is
/// consulted only when there is no record at all.
const WSFETCH_EXIT_OUTPUT_CONTRACT: i32 = 11;

/// What a drain attempt means for the Attempt — pure over
/// `(record, exec outcome)`, so tests construct every interleaving instead of
/// scheduling it. The order of consultation IS the contract: record first,
/// exit code only as a hint when no record exists.
#[derive(Debug, PartialEq, Eq)]
enum DrainDecision {
    /// A success record exists (its packs are already durable): patch, release.
    Publish,
    /// Permanent, author-fixable (ADR-0007): a declared `outputs:` path was
    /// not produced. Fails the step as `Config` via the existing
    /// OutputContract path.
    OutputContract(String),
    /// Permanent, operator-fixable: the egress container cannot run the
    /// helper (126/127/not-found), or it "ran" successfully without posting a
    /// record — both the signature of image/control-plane skew (an egress
    /// image predating s3-drain). Fails as `Config` NOW: an old image must
    /// not wedge the step to its budget.
    FatalConfig(String),
    /// Indeterminate or plausibly-weather: re-drive next poll, bounded by the
    /// drain escalation clock (`drain_failure`).
    Transient(String),
}

/// RECORD-FIRST classification of a drain attempt (ADR-0061 s3-drain).
///
/// - A record with no error is the drain having HAPPENED, whatever the exec
///   looked like — status frames are torn down with containers, and a lost
///   frame must never override a posted record.
/// - A record with `kind: OutputContract` is the author's contract violation,
///   carrying the helper's detail.
/// - Any other error record (`Ingest`, `RecordPost`) is weather: re-drive.
/// - **No record**: the exit code is the only hint. 11 = OutputContract (the
///   helper decided before it could post); 126/127 or an
///   executable-not-found message = the helper is not in the image (skew,
///   fatal config); **0 = fatal config too** — a current binary always POSTs
///   its record before exiting 0 (exit 12 if the POST fails), so success
///   with no record is the stale-binary signature, not a race; an exec that
///   never started, a lost frame, or any other code (10 transient, 12
///   record-POST-failed, crashes) = transient — the next poll re-drains, and
///   the helper's ingest is idempotent (`/have`-dedup) so a re-drain
///   re-uploads nothing.
fn classify_drain(
    record: Option<&scarab_workspace_client::DrainRecord>,
    exec: &DrainExecOutcome,
) -> DrainDecision {
    if let Some(rec) = record {
        return match &rec.error {
            None => DrainDecision::Publish,
            Some(err) if err.kind == scarab_workspace_client::DrainErrorKind::OutputContract => {
                DrainDecision::OutputContract(err.detail.clone())
            }
            Some(err) => DrainDecision::Transient(format!(
                "drain error record ({:?}): {}",
                err.kind, err.detail
            )),
        };
    }
    match exec {
        DrainExecOutcome::Exit(code) if *code == WSFETCH_EXIT_OUTPUT_CONTRACT => {
            DrainDecision::OutputContract(
                "a declared `outputs:` path was not produced (helper exit 11; \
                 the drain record itself did not survive to carry the detail)"
                    .to_string(),
            )
        }
        DrainExecOutcome::Exit(code) if *code == 126 || *code == 127 => {
            DrainDecision::FatalConfig(format!(
                "the egress container cannot execute `scarab-wsfetch drain` \
                 (exit {code}) — probable image/control-plane skew: the \
                 workspace fetcher image predates ADR-0061 s3-drain. Publish \
                 the matching scarab-wsfetch image BEFORE rolling the control \
                 plane."
            ))
        }
        DrainExecOutcome::Failure(msg) if names_missing_executable(msg) => {
            DrainDecision::FatalConfig(format!(
                "the egress container cannot execute `scarab-wsfetch drain` — \
                 probable image/control-plane skew (publish the matching \
                 scarab-wsfetch image BEFORE rolling the control plane): {msg}"
            ))
        }
        // Success with NO record is fatal config, not weather: a current
        // binary always POSTs its record before exiting 0 (a failed POST is
        // exit 12), and this exec completed before the record GET ran, so
        // 0-without-record is precisely the stale-binary signature — an old
        // wsfetch with no subcommands ignores the `drain` argv, runs fetch,
        // and exits 0 having published nothing. Re-driving it re-runs the
        // same binary forever.
        // The class stays FatalConfig (ticket e140121, amendment 3: the
        // Transient flip's counterexamples cannot occur — the fence-residue
        // sweep needs >24h while the token caps at 24h, and a PG failover
        // losing committed rows co-corrupts far more than drain records — and
        // Transient would hand a REAL stale image 5-minute escalation laps ×
        // the author's `retry:`). What changed is the CAUSE: it now names
        // both hypotheses instead of asserting only one.
        DrainExecOutcome::Exit(0) => DrainDecision::FatalConfig(
            "the drain exec reported success but the Depot holds no drain record. \
             Two known ways here: (1) the stale-binary signature — a wsfetch image \
             lacking the drain subcommand ignores the argv, runs fetch and exits 0 \
             (publish the matching wsfetch image BEFORE rolling the control plane); \
             (2) the drain record row was lost from Postgres after posting (record \
             absence is Postgres-backed and replica-independent, so this takes a \
             restore/failover that lost committed rows — audit the database if the \
             images match). A re-drive would re-run the same binary, so this fails \
             fast either way."
                .to_string(),
        ),
        DrainExecOutcome::Exit(code) => {
            DrainDecision::Transient(format!("drain helper exited {code} with no record posted"))
        }
        DrainExecOutcome::Failure(msg) => DrainDecision::Transient(format!(
            "drain exec reported failure with no record posted: {msg}"
        )),
        DrainExecOutcome::StatusLost(msg) => DrainDecision::Transient(format!(
            "drain exec status lost and no record posted: {msg}"
        )),
        DrainExecOutcome::StartFailed(msg) => {
            DrainDecision::Transient(format!("drain exec failed to start: {msg}"))
        }
    }
}

/// Does an exec failure message say the binary itself is missing? The CRI
/// spells it a few ways; all of them mean "this image has no helper", which
/// is skew, not weather.
fn names_missing_executable(msg: &str) -> bool {
    let msg = msg.to_ascii_lowercase();
    msg.contains("executable file not found")
        || msg.contains("no such file or directory")
        || msg.contains("command not found")
}

/// The `{run, step, attempt}` fence, verbatim off the step container's env —
/// the same strings the workspace token was minted with. The Pod LABELS also
/// carry these, but sanitized (`sanitize_label`), so they must never be used
/// to address the drain record.
///
/// The env is part of the Pod spec, so it is not trusted alone (git-bug
/// 13f0c09): the Pod's name is [`pod_name`] of its fence, set by the executor
/// at create and out of every placement layer's reach, so a fence whose name
/// is not this Pod's name is refused (`None`).
fn pod_fence(pod: &Pod) -> Option<(String, String, String)> {
    let fence = pod_env_fence(pod)?;
    let named = pod_name_for(&fence.0, &fence.1, &fence.2);
    if pod.metadata.name.as_deref() != Some(named.as_str()) {
        tracing::warn!(
            pod = ?pod.metadata.name,
            run = %fence.0,
            step = %fence.1,
            attempt = %fence.2,
            "the step container's fence env does not match the Pod's name; refusing it"
        );
        return None;
    }
    Some(fence)
}

/// The fence env on the step container, unchecked; see [`pod_fence`].
fn pod_env_fence(pod: &Pod) -> Option<(String, String, String)> {
    let container = pod
        .spec
        .as_ref()?
        .containers
        .iter()
        .find(|c| c.name == STEP_CONTAINER)?;
    let env = container.env.as_ref()?;
    let get = |key: &str| {
        env.iter()
            .find(|e| e.name == key)
            .and_then(|e| e.value.clone())
    };
    Some((
        get("SCARAB_RUN")?,
        get("SCARAB_STEP")?,
        get("SCARAB_ATTEMPT")?,
    ))
}

impl From<String> for DriveErr {
    fn from(s: String) -> Self {
        DriveErr::Transient(s)
    }
}

impl From<&str> for DriveErr {
    fn from(s: &str) -> Self {
        DriveErr::Transient(s.to_string())
    }
}

fn init_container_running(pod: &Pod, name: &str) -> bool {
    pod.status
        .as_ref()
        .and_then(|s| s.init_container_statuses.as_ref())
        .into_iter()
        .flatten()
        .any(|c| c.name == name && c.state.as_ref().is_some_and(|st| st.running.is_some()))
}

/// The step container's exit code once terminated, else `None`.
fn step_terminated_exit(pod: &Pod) -> Option<i32> {
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .find(|c| c.name == STEP_CONTAINER)?
        .state
        .as_ref()?
        .terminated
        .as_ref()
        .map(|t| t.exit_code)
}

/// The verdict `poll` reports for a workspace Pod whose settle leg has already
/// been driven this tick — pure, so the rule is testable without a cluster.
/// `harvesting` is whether an artifact store is wired (see `artifact_harvest_owed`).
///
/// The settle (workspace snapshot + artifact harvest) runs in the egress NATIVE
/// sidecar, which does NOT gate the Pod phase: a workspace Pod reports its
/// terminal phase the instant the step container exits, BEFORE settle has
/// patched the annotations that `output()`/`artifacts()` read. The orchestrator
/// indexes those on the terminal verdict exactly once, so reporting that verdict
/// early loses them permanently. `drive_workspace` touches `egress-done` only
/// after patching, so the sidecar still running IS "settle incomplete".
///
/// Two verdicts are withheld while their settle products are still outstanding,
/// and the shapes differ because what they owe differs:
///
/// - **Succeeded** (98ea804) owes BOTH the workspace snapshot root and the
///   artifact index. The sidecar terminating is the single signal that covers
///   both, so it is withheld for the sidecar's whole lifetime.
/// - **Failed on the step's own exit code** (a28a173) owes only the artifact
///   index — a failed step's workspace is not an output — so it is withheld
///   precisely while that harvest is still owed, and not one poll longer. Once
///   the index is on the Pod the failure is reported immediately, even if the
///   sidecar has yet to drain: a wedged sidecar must not be able to hide a
///   verdict we already know.
///
/// EVERY other verdict passes through verbatim — an infra failure, a timeout, a
/// config failure or a lost Pod must never be masked as Running — and the
/// scheduler's next poll drives settle to done, so this is deterministic rather
/// than a sleep. Withholding is bounded by the engine's step-timeout backstop.
/// A **third** rule, added by ADR-0061 part 4 (s4). See
/// [`workspace_snapshot_lost`] — the short version is that the two rules above
/// withhold `Succeeded` while the sidecar *proxy* says the settle is in flight,
/// and this one refuses `Succeeded` outright when the sidecar is gone and the
/// settle's *product* is not there.
/// What `poll` does with a workspace Pod before it execs into the egress
/// sidecar (git-bug 0440e6a, red team R2-K1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkspaceLeg {
    /// Drive the settle (`drive_workspace`): the egress is gone (a no-op) or
    /// may still answer an exec.
    Drive,
    /// Skip it: the egress still shows `running` past the
    /// [`sidecar_reporting_ceiling_passed`] — a node that stopped reporting,
    /// where no exec into it (drain, harvest, release) can land. A failed exec
    /// there is not weather to retry: returned as Transient on every poll, it
    /// errored the launch intent to its poison ceiling and dead-lettered the
    /// Run, and kept [`settled_state`]'s own ceiling verdict unreachable.
    PastCeiling,
}

fn workspace_leg(pod: &Pod, now_secs: i64) -> WorkspaceLeg {
    if init_container_running(pod, WORKSPACE_EGRESS_CONTAINER)
        && sidecar_reporting_ceiling_passed(pod, now_secs)
    {
        WorkspaceLeg::PastCeiling
    } else {
        WorkspaceLeg::Drive
    }
}

/// Did the step declare artifacts of record (`artifacts:`, ADR-0052)? Read
/// off the Pod (`scarab.io/artifact-globs`, set by `build_pod`), so it
/// survives a control-plane restart.
fn declares_artifacts(pod: &Pod) -> bool {
    pod.metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(ANNOTATION_ARTIFACT_GLOBS))
        .and_then(|v| serde_json::from_str::<Vec<String>>(v).ok())
        .is_some_and(|globs| !globs.is_empty())
}

/// The step's own non-zero exit, as the verdict a Pod held `Running` by a
/// sidecar that will never be reported terminating can no longer deliver
/// (git-bug 0440e6a): the kubelet keeps the phase `Running` until every
/// sidecar stopped, so without this the step waits out its timeout and
/// lands as `Timeout` — a verdict about the wrong thing.
fn frozen_step_failure(pod: &Pod) -> Option<ExecState> {
    let code = step_terminated_exit(pod).filter(|c| *c != 0)?;
    let (class, cause) = classify_failed_pod(pod, Some(code));
    Some(ExecState::Failed {
        exit_code: Some(code),
        class,
        cause,
    })
}

fn settled_state(pod: &Pod, harvesting: bool, now_secs: i64) -> ExecState {
    // The results-egress drain is owed on a workspace Pod too (ADR-0042):
    // see `results_settled_state`.
    let state = results_settled_state(pod, now_secs);
    // The workspace egress still showing `running` is "settle in flight" —
    // until the sidecar reporting ceiling (red team R3 on git-bug f02588d):
    // past it a live kubelet has SIGKILLed and reported every sidecar, so a
    // status frozen at `running` is a lost node, and the sidecar is as gone
    // as if it had been seen to terminate. Withholding on it hung the step
    // `Running` until its timeout (`Timeout`, never retried) on every
    // workspace Pod — the default path.
    let settling = init_container_running(pod, WORKSPACE_EGRESS_CONTAINER)
        && !sidecar_reporting_ceiling_passed(pod, now_secs);
    // The kubelet holds the phase `Running` until every sidecar stopped, and
    // a lost node never reports them: the step's own exit 0 is the verdict
    // to settle on once the egress is gone (the snapshot rule below decides
    // whether it can stand).
    let state = match state {
        ExecState::Running
            if !settling
                && is_workspace_pod(pod)
                && sidecar_reporting_ceiling_passed(pod, now_secs)
                && step_terminated_exit(pod) == Some(0)
                && !(results_draining(pod) && !results_drain_overdue(pod, now_secs)) =>
        {
            ExecState::Succeeded
        }
        // Its non-zero twin (git-bug 0440e6a): the step's own failure is the
        // verdict once the egress can no longer be reported.
        ExecState::Running
            if !settling
                && is_workspace_pod(pod)
                && sidecar_reporting_ceiling_passed(pod, now_secs) =>
        {
            frozen_step_failure(pod).unwrap_or(ExecState::Running)
        }
        other => other,
    };
    match state {
        ExecState::Succeeded if settling => ExecState::Running,
        // ADR-0061 part 4: an Attempt is not `Succeeded` until its Workspace
        // Snapshot is durable. The sidecar being gone is not proof that it is —
        // see `workspace_snapshot_lost`.
        ExecState::Succeeded if workspace_snapshot_lost(pod, now_secs) => ExecState::Failed {
            exit_code: None,
            // The step's process DID run, so a side effect is possible: the
            // engine's retry has to be the at-least-once kind (CONTEXT.md §2),
            // not the "safe, it never started" kind.
            class: FailureClass::Infra {
                never_started: false,
            },
            cause: Some(
                "workspace snapshot lost: the step exited 0 but its egress sidecar \
                 died before the drain recorded a root — the emptyDir is gone and \
                 the snapshot can never be produced (ADR-0061 part 4)"
                    .to_string(),
            ),
        },
        // The artifacts twin of the rule above (git-bug 0440e6a, red team
        // K1): the egress is gone (or past the reporting ceiling) and the
        // harvest of DECLARED artifacts never recorded its index — the
        // artifacts lived on the Pod's emptyDir and can never be harvested
        // now. Reporting `Succeeded` would index none and mark the step green
        // with its artifacts of record silently missing. Same at-least-once
        // Infra verdict. A step that declared none owes only the empty index,
        // which `artifacts()` already reads as `[]`, so it may succeed.
        ExecState::Succeeded
            if artifact_harvest_owed(pod, harvesting) && declares_artifacts(pod) =>
        {
            ExecState::Failed {
                exit_code: None,
                class: FailureClass::Infra {
                    never_started: false,
                },
                cause: Some(
                    "artifacts lost: the step exited 0 but its egress sidecar was lost \
                     before the declared artifacts were harvested — they lived on the \
                     Pod's emptyDir and can never be collected (ADR-0052)"
                        .to_string(),
                ),
            }
        }
        ExecState::Failed {
            class: FailureClass::Step,
            ..
        } if settling && artifact_harvest_owed(pod, harvesting) => ExecState::Running,
        other => other,
    }
}

/// The results-egress native sidecar's container name (ADR-0042).
const RESULTS_EGRESS_CONTAINER: &str = "scarab-results-egress";

/// Is the results-egress drain still in flight on this Pod? (ADR-0042; slice
/// b, judge-b23 J1.) True while the Pod's **spec** declares the
/// [`RESULTS_EGRESS_CONTAINER`] native sidecar and its status does not show it
/// terminated.
///
/// On k8s a step's named results are NOT handed back through
/// `Executor::results` (the port default, empty): the sidecar, SIGTERMed by
/// the kubelet after the step container exits, drains `/scarab/results` and
/// POSTs it to the fence-scoped ingest endpoint, which answers 202 only after
/// `Db::set_step_results` committed — and the sidecar exits 0 only after that
/// 202 (any other answer, a 200 included, is retried, and when its bounded
/// retries fail it exits non-zero). So
/// "terminated" means "committed, or the drain failed"; anything before it may
/// be a drain whose results are not in the store yet. The engine completes a
/// step's DeploymentRequests from the stored results at `Succeeded`, so
/// reporting `Succeeded` before this flips false could read them before they
/// land — under either reading of whether a native sidecar gates the Pod
/// phase.
///
/// - No sidecar declared (results egress not configured) → never draining:
///   the Pod's verdict is unchanged.
/// - Terminated, exit 0 or not → not draining. A failed drain (non-zero, or
///   SIGKILLed at the grace period) reads as results missing — a Deploy Step
///   then fails `DeploymentRequestIncomplete`, its reason naming the failed
///   delivery ([`pod_results_delivery_failure`], git-bug `0cb5895`) rather
///   than the author's results.
/// - `waiting` with a previous termination (a crash-looping sidecar the
///   kubelet will not restart once the step is done) → not draining either:
///   nothing is in flight, and withholding would only run out the clock.
/// - No status entry, or `running` → draining.
///
/// This is the *observation* only; how long it may withhold a verdict is
/// bounded by [`results_drain_overdue`] (git-bug `f02588d`), applied in
/// [`results_settled_state`].
fn results_draining(pod: &Pod) -> bool {
    let declared = pod
        .spec
        .as_ref()
        .and_then(|s| s.init_containers.as_ref())
        .into_iter()
        .flatten()
        .any(|c| c.name == RESULTS_EGRESS_CONTAINER);
    if !declared {
        return false;
    }
    let settled = pod
        .status
        .as_ref()
        .and_then(|s| s.init_container_statuses.as_ref())
        .into_iter()
        .flatten()
        .find(|c| c.name == RESULTS_EGRESS_CONTAINER)
        .is_some_and(|c| {
            let state = c.state.as_ref();
            state.is_some_and(|st| st.terminated.is_some())
                || (state.is_some_and(|st| st.waiting.is_some())
                    && c.last_state
                        .as_ref()
                        .is_some_and(|st| st.terminated.is_some()))
        });
    !settled
}

/// How the results-egress drain **failed** on this Pod, or `None` (ADR-0042;
/// git-bug `0cb5895`). `Some` when the Pod's spec declares the
/// [`RESULTS_EGRESS_CONTAINER`] native sidecar and its status shows it
/// terminated non-zero — its bounded POST retries gave up (exit 1), or the
/// kubelet SIGKILLed it at the termination grace (137) — either now or as its
/// previous termination while it waits (a crash-looping sidecar the kubelet
/// will not restart once the step is done). The clause names the exit code and
/// the kubelet's reason when it gave one.
///
/// Also `Some` when the drain is still unobserved-as-finished (no status, or
/// `running`) but [`results_drain_overdue`] at `now_secs` (git-bug
/// `f02588d`): the verdict was released without the sidecar's word, so a
/// missing result is an UNCONFIRMED delivery — most likely a lost node — not
/// the author's omission.
///
/// `None` for no sidecar (results egress not configured), an exit 0 (the POST
/// committed), and a drain still in flight or never observed within its bound
/// — nothing proves a failure, so the author-facing reason stands.
fn pod_results_delivery_failure(pod: &Pod, now_secs: i64) -> Option<String> {
    let declared = pod
        .spec
        .as_ref()
        .and_then(|s| s.init_containers.as_ref())
        .into_iter()
        .flatten()
        .any(|c| c.name == RESULTS_EGRESS_CONTAINER);
    if !declared {
        return None;
    }
    let status = pod
        .status
        .as_ref()
        .and_then(|s| s.init_container_statuses.as_ref())
        .into_iter()
        .flatten()
        .find(|c| c.name == RESULTS_EGRESS_CONTAINER);
    let terminated = status.and_then(|status| match status.state.as_ref() {
        Some(st) if st.terminated.is_some() => st.terminated.as_ref(),
        Some(st) if st.waiting.is_some() => status
            .last_state
            .as_ref()
            .and_then(|l| l.terminated.as_ref()),
        _ => None,
    });
    let Some(terminated) = terminated else {
        // Never seen to finish. Only the bound turns that into a reason.
        if results_draining(pod) && results_drain_overdue(pod, now_secs) {
            let bound = results_drain_bound_secs(pod);
            return Some(format!(
                "the results sidecar `{RESULTS_EGRESS_CONTAINER}` never reported \
                 terminating within {bound}s of its drain beginning (its node may be \
                 lost), so the delivery is unconfirmed"
            ));
        }
        return None;
    };
    if terminated.exit_code == 0 {
        return None;
    }
    let why = terminated
        .reason
        .as_deref()
        .filter(|r| !r.trim().is_empty())
        .map(|r| format!(" ({r})"))
        .unwrap_or_default();
    Some(format!(
        "the results sidecar `{RESULTS_EGRESS_CONTAINER}` exited {}{why}",
        terminated.exit_code
    ))
}

/// The Kubernetes default `terminationGracePeriodSeconds`, used when a Pod's
/// spec does not carry one (the API server defaults it, so this is only a
/// fallback for a spec read before defaulting).
const K8S_DEFAULT_TERMINATION_GRACE_SECS: i64 = 30;

/// Slack past the termination grace before a results drain that never
/// reported finishing stops withholding the verdict (git-bug `f02588d`): the
/// kubelet's status sync lag plus a margin — mostly a margin for **clock
/// skew**, since the bound compares the control plane's wall clock with a
/// `finishedAt` stamped by the node's (review safety S1): Kubernetes does not
/// keep the two in step, and a node running behind would otherwise release a
/// healthy drain's verdict early. A drain the kubelet is alive to manage is
/// SIGKILLed at the grace and reported well inside this.
const RESULTS_DRAIN_SLACK_SECS: i64 = 300;

/// Has every native sidecar of this Pod had its chance to report terminating
/// at `now_secs`? True once the step container's `finishedAt` +
/// [`results_drain_bound_secs`] has passed: the kubelet SIGKILLs a finished
/// Pod's sidecars within its `terminationGracePeriodSeconds` and reports them
/// well inside the slack, so a sidecar still showing `running` past this
/// ceiling belongs to a node that stopped reporting (red team R3 on git-bug
/// `f02588d`). No `finishedAt`, or a broken clock (`i64::MIN`), → never.
fn sidecar_reporting_ceiling_passed(pod: &Pod, now_secs: i64) -> bool {
    step_terminated_finished_at(pod)
        .is_some_and(|finished| now_secs >= finished.saturating_add(results_drain_bound_secs(pod)))
}

/// How long after its drain could begin ([`results_drain_began_at`]) a
/// results drain may withhold the verdict: the Pod's
/// `terminationGracePeriodSeconds` (the kubelet SIGKILLs the sidecar at it)
/// plus [`RESULTS_DRAIN_SLACK_SECS`].
fn results_drain_bound_secs(pod: &Pod) -> i64 {
    let grace = pod
        .spec
        .as_ref()
        .and_then(|s| s.termination_grace_period_seconds)
        .unwrap_or(K8S_DEFAULT_TERMINATION_GRACE_SECS)
        .max(0);
    grace.saturating_add(RESULTS_DRAIN_SLACK_SECS)
}

/// Has a results drain that is still not seen to finish outlived its bound at
/// `now_secs` (unix seconds)? (git-bug `f02588d`.) True once the step
/// container's `finishedAt` + [`results_drain_bound_secs`] has passed.
///
/// A live kubelet ends the sidecar inside that bound (SIGKILL at the grace)
/// and reports it, so the only Pod still showing the drain in flight past it
/// is one whose kubelet stopped reporting — a lost node. Withholding there
/// gains nothing (no status will ever arrive) and costs the step: it would sit
/// `Running` until the engine's step timeout and fail `Timeout`, which is
/// never auto-retried, although the step exited 0 and its side effect most
/// likely landed. No `finishedAt` (the step's exit not yet reported) → no
/// bound: there is no exit to measure from, and the engine's step timeout
/// remains the backstop.
///
/// A drain whose start is unknown because a later-declared sidecar (the
/// workspace egress) never reported terminating is overdue once the
/// [`sidecar_reporting_ceiling_passed`] (red team R3): before it that
/// sidecar may still be settling; past it, its status is frozen by a lost
/// node and no start will ever be observed — "no bound" there left the
/// verdict withheld until the step timeout on every workspace Pod.
fn results_drain_overdue(pod: &Pod, now_secs: i64) -> bool {
    match results_drain_began_at(pod) {
        Some(began) => now_secs >= began.saturating_add(results_drain_bound_secs(pod)),
        None => sidecar_reporting_ceiling_passed(pod, now_secs),
    }
}

/// When the results sidecar's drain could begin (unix seconds), or `None`
/// when that is not known yet — no bound applies then (review correctness
/// F5). The kubelet stops a finished Pod's native sidecars in REVERSE
/// declaration order, and the results egress is declared FIRST: every
/// sidecar declared after it — the workspace egress, whose settle may run its
/// own long grace, and any service sidecar — stops before the results sidecar
/// is even signalled. So the drain begins at the later of the step
/// container's exit and those sidecars' terminations; measured from the
/// step's exit alone, a long workspace settle used up the results drain's
/// bound and a workspace Pod was released mid-drain.
///
/// `None` while the step's exit is unreported, or while a later-declared
/// sidecar has not terminated (or terminated without a `finishedAt`): the
/// results sidecar has not started draining, so there is nothing to bound
/// yet, and the engine's step timeout stays the backstop.
fn results_drain_began_at(pod: &Pod) -> Option<i64> {
    let mut began = step_terminated_finished_at(pod)?;
    let declared = pod.spec.as_ref()?.init_containers.as_deref().unwrap_or(&[]);
    let after_results = declared
        .iter()
        .skip_while(|c| c.name != RESULTS_EGRESS_CONTAINER)
        .skip(1)
        .filter(|c| c.restart_policy.as_deref() == Some("Always"));
    let statuses = pod
        .status
        .as_ref()
        .and_then(|s| s.init_container_statuses.as_deref())
        .unwrap_or(&[]);
    for sidecar in after_results {
        let status = statuses.iter().find(|st| st.name == sidecar.name)?;
        let terminated = match status.state.as_ref() {
            Some(st) if st.terminated.is_some() => st.terminated.as_ref(),
            Some(st) if st.waiting.is_some() => status
                .last_state
                .as_ref()
                .and_then(|l| l.terminated.as_ref()),
            _ => None,
        }?;
        began = began.max(terminated.finished_at.as_ref()?.0.as_second());
    }
    Some(began)
}

/// The step container's `finishedAt` (unix seconds), once terminated.
fn step_terminated_finished_at(pod: &Pod) -> Option<i64> {
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .find(|c| c.name == STEP_CONTAINER)?
        .state
        .as_ref()?
        .terminated
        .as_ref()?
        .finished_at
        .as_ref()
        .map(|t| t.0.as_second())
}

/// [`pod_state`] with `Succeeded` withheld (reported `Running`) while the
/// results-egress drain is in flight ([`results_draining`]) — but only until
/// that drain is [`results_drain_overdue`] at `now_secs` (git-bug `f02588d`).
/// Past the bound the step's own exit 0 is the verdict: `Succeeded`, and a
/// result that never arrived reads as missing, its reason naming the
/// unconfirmed delivery ([`pod_results_delivery_failure`], git-bug `0cb5895`).
///
/// The bound applies to both shapes a lost node leaves behind: phase
/// `Succeeded` with the sidecar still showing `running` (or no status), and —
/// the usual one, since the kubelet holds the phase non-terminal until every
/// container including native sidecars has stopped — phase `Running` with the
/// step container terminated exit 0 and the sidecar still showing in flight.
/// The latter is promoted to `Succeeded` only past the bound and only when a
/// results sidecar is declared; every other `Running` passes through.
///
/// Every other verdict passes through verbatim — a failed or lost Pod owes no
/// results the engine would read. Pure: the scheduler's next poll re-derives
/// it from the Pod.
fn results_settled_state(pod: &Pod, now_secs: i64) -> ExecState {
    let draining = results_draining(pod);
    let overdue = draining && results_drain_overdue(pod, now_secs);
    match pod_state(pod) {
        // Waiting for a node an autoscaler may still bring (git-bug 1166c30).
        ExecState::Failed { .. } if unschedulable_within_grace(pod, now_secs) => ExecState::Pending,
        ExecState::Succeeded if draining && !overdue => ExecState::Running,
        ExecState::Running if overdue && step_terminated_exit(pod) == Some(0) => {
            ExecState::Succeeded
        }
        // A non-zero exit held `Running` by the overdue drain (git-bug
        // 0440e6a): its own failure is the verdict, not the step timeout.
        ExecState::Running if overdue => frozen_step_failure(pod).unwrap_or(ExecState::Running),
        other => other,
    }
}

/// Wall-clock unix seconds, the `now` the pure verdict functions take.
fn unix_now_secs() -> i64 {
    unix_secs(std::time::SystemTime::now())
}

/// `t` as unix seconds — failing CLOSED (review safety S5): a clock before
/// the epoch is broken, and reads as the earliest possible instant, so no
/// time-based bound ([`results_drain_overdue`]) is ever past on it and the
/// verdict stays withheld (the engine's step timeout remains the backstop).
/// `i64::MAX` here made every drain "overdue" and released `Succeeded` while
/// results were still in flight.
fn unix_secs(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(i64::MIN)
}

/// Is this a Pod on the workspace flow?
///
/// Derived from the Pod's **spec** — the egress barrier container exists — rather
/// than from an annotation. Two reasons: it survives a control-plane restart with
/// no in-memory state, and it does not re-create the conflation git-bug 7f05f39
/// was about (an annotation whose *presence* meant one thing and whose
/// *emptiness* meant another).
fn is_workspace_pod(pod: &Pod) -> bool {
    pod.spec
        .as_ref()
        .and_then(|s| s.init_containers.as_ref())
        .into_iter()
        .flatten()
        .any(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
}

/// Did this Pod's Workspace Snapshot get lost? (ADR-0061 part 4.)
///
/// True when a workspace Pod's step exited **0**, its egress sidecar is **gone**,
/// and `scarab.io/workspace-root` was never recorded. That combination means the
/// snapshot does not exist and never will: the workspace lived on the Pod's
/// `emptyDir`, the barrier that held the Pod open for the drain has been released
/// or killed, and there is nothing left to drain.
///
/// # Why this is not already covered by withholding
///
/// [`settled_state`]'s first rule withholds `Succeeded` while the sidecar is
/// running, on the reasoning that `drive_workspace` releases the sidecar only
/// *after* patching the root. That is true of the release, and it is not true of
/// every way a sidecar can die:
///
/// - the node vanishes (spot reclaim, the case ADR-0061 part 4 is written about) —
///   the kubelet stops reporting, and whatever status was last observed is what
///   `settled_state` sees;
/// - the Pod is deleted and the 600 s `terminationGracePeriodSeconds` elapses, so
///   the kubelet **SIGKILL**s a sidecar that was deliberately ignoring SIGTERM;
/// - anything else that kills the container out from under the barrier.
///
/// In each of those the sidecar has terminated without the annotation, so the
/// proxy says "settled" while the product is absent. Reporting `Succeeded` there
/// puts a claim in the durable record that the record cannot back — a step marked
/// green with no evidence, and dependents launched against a snapshot that does
/// not exist. That is the one thing this product may not do (CONTEXT.md §2), and
/// it is worth restating that the engine will not catch it downstream: on
/// `Succeeded` it records `output()` *if `Some`* and finalises the step either way
/// (`scheduler.rs`, the `ExecState::Succeeded` arm).
///
/// # Why a failure and not more withholding
///
/// Withholding forever would hang the Run, and there is nothing to wait for: the
/// drain leg is gated on the sidecar being alive, so a dead sidecar means the
/// snapshot can never appear. ADR-0061 part 4 names the answer — *"missing/late
/// durability report = infrastructure failure class → retry"*. So the verdict is
/// `Infra { never_started: false }`, the attempt's budget is consumed, and a
/// bounded retry re-runs the step on (probably) another node. A step that keeps
/// losing its node keeps failing and dead-letters, which is honest.
///
/// A **failed** step is deliberately not covered: its workspace is not an output
/// (`drive_workspace` snapshots successful steps only), so there is no snapshot to
/// owe. Its *artifacts* are owed, and [`artifact_harvest_owed`] is that rule.
///
/// "Gone" includes a sidecar whose status is frozen at `running` past the
/// [`sidecar_reporting_ceiling_passed`] at `now_secs` — the lost node itself
/// (red team R3 on git-bug `f02588d`): it will never be seen to terminate.
fn workspace_snapshot_lost(pod: &Pod, now_secs: i64) -> bool {
    is_workspace_pod(pod)
        && step_terminated_exit(pod) == Some(0)
        && (!init_container_running(pod, WORKSPACE_EGRESS_CONTAINER)
            || sidecar_reporting_ceiling_passed(pod, now_secs))
        && !pod
            .metadata
            .annotations
            .as_ref()
            .is_some_and(|a| a.get(ANNOTATION_WS_ROOT).is_some_and(|v| !v.is_empty()))
}

/// Whether the settle leg still owes an artifact harvest for this Pod (ADR-0052)
/// — pure and derived entirely from the Pod, so it survives a control-plane
/// restart and every re-poll reaches the same verdict.
///
/// Owed for EVERY terminated step, whatever its exit code (a28a173): a failing
/// step's artifacts are evidence — often THE evidence — and the scheduler indexes
/// them off the `Failed` verdict exactly as it does off `Succeeded`.
///
/// The egress barrier must stay closed while this is true: releasing it lets the
/// Pod report its terminal phase, and the orchestrator indexes a step's artifacts
/// off that verdict exactly once (98ea804). It flips false only once the harvest
/// has recorded its index on the Pod — including the EMPTY index of a step that
/// published nothing — which is also what makes a re-harvest once-only.
fn artifact_harvest_owed(pod: &Pod, harvesting: bool) -> bool {
    harvesting
        && step_terminated_exit(pod).is_some()
        && !pod
            .metadata
            .annotations
            .as_ref()
            .is_some_and(|a| a.contains_key(ANNOTATION_ARTIFACTS))
}

// `pack_dir` lived here: it tarred a control-plane tempdir for the feed leg's
// `exec` tunnel and for the debug Pod's copy of it. Both are deleted (ADR-0061
// s3-feed). `dir_stats` lived here too — the s0 measurement walk over the
// drain's CP tempdir — and died with the drain tunnel (s3-drain): the
// DrainRecord now carries `files`/`tree_bytes` measured where the tree
// actually is. Only the artifact harvest still *unpacks* a tar
// (`unpack_dir`), produced inside the Pod by `tar -cf -`.

/// Unpack a tar stream into `dir`.
fn unpack_dir(bytes: &[u8], dir: &std::path::Path) -> Result<(), String> {
    let mut archive = tar::Archive::new(bytes);
    archive.unpack(dir).map_err(|e| format!("tar unpack: {e}"))
}

#[async_trait]
impl Executor for K8sExecutor {
    async fn launch(&self, step: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        let pods = self.pods()?;
        let name = pod_name(step);

        // ADR-0061 s3-feed, fail-closed and BEFORE any Pod exists: a Step with
        // input snapshots is provisioned by the fetcher talking to the workspace
        // service, and there is no control-plane feed to fall back on. Refusing
        // here (rather than creating a Pod whose `/workspace` would silently be
        // empty) is the whole point — an empty workspace does not fail, it
        // produces a wrong answer, and a wrong answer in the durable record is
        // the one thing this product may not do (CONTEXT.md §2).
        workspace_feed_is_satisfiable(
            spec,
            self.workspace_cas.is_some(),
            self.workspace_fetch.as_ref(),
        )
        .map_err(ExecError::Launch)?;
        sandbox_is_launchable(spec).map_err(ExecError::Launch)?;

        // Re-attach: if the Pod already exists (a prior launch we may not have
        // observed completing), adopt it instead of creating a duplicate.
        let existing = pods
            .get_opt(&name)
            .await
            .map_err(|e| ExecError::Launch(e.to_string()))?;
        if let Some(pod) = existing {
            return self.adopt(&pods, pod, step, spec).await;
        }

        let pod = build_pod(
            &name,
            &self.namespace,
            step,
            spec,
            self.results_egress.as_ref(),
            self.default_step_timeout_secs,
            self.workspace_cas.is_some(),
            self.workspace_fetch.as_ref(),
        );
        // ADR-0055: stamp the baseline, merge the named PlacementProfiles + the
        // governed k8s_overlay, and apply requested resources — fallible because a
        // named profile might not exist in the registry (fail-closed).
        // A refusal of the step author's overlay is the step's to fail with
        // (`Refused` → a `Config` failure naming the field), not a launch
        // error the scheduler retries until it dead-letters the Run.
        // Kept to ask the API server, if it refuses the Pod, whether the
        // step's overlay is the cause (below).
        let unplaced = spec.k8s_overlay.is_some().then(|| pod.clone());
        let pod = apply_placement(pod, &step.step.0, spec, &self.placement)
            .map_err(PlacementError::into_exec_error)?;
        let pod = with_unschedulable_grace(pod, self.unschedulable_grace_secs);
        match pods.create(&PostParams::default(), &pod).await {
            Ok(created) => {
                self.ensure_step_secrets(&name, &created, step, spec)
                    .await?;
                Ok(ExecHandle(name))
            }
            // A concurrent launcher (or a re-drive) won the create race — the
            // Pod now exists. Adopt it, but still upsert its Secrets: the create
            // winner may have created the Pod and not (yet) provisioned them,
            // and a Pod that mounts a Secret which never appears stays in
            // FailedMount forever. Fetch the live Pod so the Secrets are
            // owner-referenced to it, mirroring the re-attach path above.
            Err(kube::Error::Api(ae)) if ae.code == 409 => {
                match pods
                    .get_opt(&name)
                    .await
                    .map_err(|e| ExecError::Launch(e.to_string()))?
                {
                    Some(pod) => self.adopt(&pods, pod, step, spec).await,
                    None => Ok(ExecHandle(name)),
                }
            }
            // An overlay that keeps to the author's fields can still make a
            // Pod the API server refuses (a label value it does not accept, a
            // memory request above the limit, a field Pod Security or a
            // LimitRange denies with a 403). Ask it twice with dry runs: the
            // same Pod is denied again (the denial was not of the moment) and
            // the Pod without the overlay passes (the overlay is the cause).
            // Then the step fails with the API's reason instead of a launch
            // error the scheduler retries until the Run dead-letters. A
            // denial gone by the dry run (a ServiceAccount not there yet, a
            // webhook that answers per call) and an invalid operator
            // baseline or profile (its dry run fails too) stay launch errors.
            // A Pod the chart's step Pod admission policy refuses (git-bug
            // 07f0de3) fails the step the same way: the refusal is permanent,
            // so a retry would only dead-letter the Run.
            Err(e) => {
                if let Some(refused) = admission_policy_refusal(&e) {
                    return Err(refused);
                }
                let refusal = match (&e, unplaced) {
                    (kube::Error::Api(ae), Some(unplaced))
                        if overlay_may_be_refused(ae.code, &ae.message) =>
                    {
                        let again = dry_run_create(&pods, &pod).await;
                        // Only a Pod denied again is worth the second request.
                        let passes_without = match again {
                            DryRun::Denied { .. } => Some(
                                self.passes_without_overlay(&pods, unplaced, &step.step.0, spec)
                                    .await,
                            ),
                            _ => None,
                        };
                        overlay_refusal(ae.code, &ae.message, Some(&again), passes_without)
                    }
                    _ => None,
                };
                Err(refusal.unwrap_or_else(|| ExecError::Launch(e.to_string())))
            }
        }
    }

    async fn poll(&self, handle: &ExecHandle) -> Result<ExecState, ExecError> {
        let pods = self.pods()?;
        match pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?
        {
            Some(pod) => {
                // Workspace orchestration (ADR-0029/0045): feed the init
                // container / snapshot the finished workspace. Both legs are
                // idempotent and derive ALL state from the Pod itself, so an
                // adopted Pod after a control-plane restart resumes cleanly.
                if self.workspace_cas.is_some() {
                    // Decided BEFORE any exec into the egress (git-bug
                    // 0440e6a): past the sidecar reporting ceiling an egress
                    // still showing `running` is a lost node, so every exec
                    // into it fails, and `drive_workspace`'s Transient return
                    // kept `settled_state`'s ceiling verdict unreachable — the
                    // Pod errored on every poll until its Run dead-lettered.
                    // Skip straight to that verdict, which owns what a lost
                    // node forfeits: no root, or declared artifacts never
                    // harvested, is the retried Infra failure — never green.
                    let now = unix_now_secs();
                    if workspace_leg(&pod, now) == WorkspaceLeg::PastCeiling {
                        return Ok(settled_state(&pod, self.artifact_store.is_some(), now));
                    }
                    match self.drive_workspace(&pods, &pod).await {
                        Ok(()) => {}
                        // Permanent and author-fixable (ADR-0007): the step ran and
                        // exited 0, but did not honor its declared `outputs:`
                        // contract. Retrying the identical spec cannot fix it, so
                        // fail fast with a developer verdict (`Config`) rather than
                        // burn the infra retry budget and dead-letter as an
                        // operator problem it is not. The Pod is left for its logs.
                        Err(DriveErr::OutputContract(msg)) => {
                            eprintln!("scarab-executor: {msg} (pod {})", handle.0);
                            // Terminal verdict: nothing more is owed from the
                            // workspace, so release the egress sidecar before
                            // reporting it (e10cf7e). This bail happens BEFORE
                            // drive_workspace's own release, and the sidecar
                            // ignores SIGTERM by design — without the touch it
                            // loops forever and the Pod stays phase-Running,
                            // holding node resources and its emptyDir, matched
                            // by no reaper. Releasing forfeits nothing: the Pod
                            // terminates and is kept for its logs exactly like
                            // the normal failed path — deliberately NOT an
                            // executor.cancel from the scheduler, which would
                            // delete the Pod and destroy the logs. Best-effort,
                            // and best-effort is ALL there is: this return is a
                            // terminal verdict, the scheduler settles the
                            // Attempt and marks it dispatched, and NO later
                            // poll re-enters this arm — so this exec is the one
                            // and only release attempt. If it fails, the
                            // SIGTERM-proof sidecar strands the Pod
                            // phase-Running until an operator acts (the error
                            // log below names the remedy). The failure must
                            // never mask or alter the classification. Artifact
                            // harvest is skipped on this arm because drive
                            // bailed before it — pre-existing, out of scope
                            // here.
                            if let Err(e) = self.release_egress_sidecar(&pods, &handle.0).await {
                                tracing::error!(
                                    pod = %handle.0,
                                    container = WORKSPACE_EGRESS_CONTAINER,
                                    marker = %egress_done_marker(),
                                    error = %e,
                                    "egress release failed on a terminal verdict — this was \
                                     the ONLY attempt (the verdict settles and no poll \
                                     re-enters this arm), so the SIGTERM-proof sidecar now \
                                     strands the Pod phase-Running until an operator acts: \
                                     `kubectl exec` a `touch` of the marker in the egress \
                                     container, or delete the Pod (forfeiting its logs)"
                                );
                            }
                            return Ok(ExecState::Failed {
                                exit_code: None,
                                class: FailureClass::Config,
                                cause: Some(msg),
                            });
                        }
                        // The step's evidence could not be made durable and
                        // never will be / took too long (ADR-0064, 4cf03d7).
                        // Through the NORMAL Failed path — like OutputContract
                        // above, NOT `ExecError::Other` — so it presents as a
                        // prompt, legible infra failure carrying its cause,
                        // never as a step-budget timeout. Post-start: the step
                        // DID run, so the author-gated `retry:` budget is the
                        // at-least-once bound (ADR-0047).
                        Err(DriveErr::EvidenceLost { cause }) => {
                            eprintln!(
                                "scarab-executor: evidence lost for pod {}: {cause}",
                                handle.0
                            );
                            // Same terminal-verdict release as the
                            // OutputContract arm above (e10cf7e): the
                            // escalation clock has ended, nothing more is owed
                            // from the workspace, and leaving the SIGTERM-proof
                            // sidecar waiting strands the Pod phase-Running
                            // forever. Best-effort, and — as above — this is
                            // the ONE attempt: the verdict settles, no poll
                            // re-enters this arm, so a failed exec here leaves
                            // the Pod stranded until an operator touches the
                            // marker or deletes it (the error log names the
                            // remedy). The release never masks or alters the
                            // classification.
                            if let Err(e) = self.release_egress_sidecar(&pods, &handle.0).await {
                                tracing::error!(
                                    pod = %handle.0,
                                    container = WORKSPACE_EGRESS_CONTAINER,
                                    marker = %egress_done_marker(),
                                    error = %e,
                                    "egress release failed on a terminal verdict — this was \
                                     the ONLY attempt (the verdict settles and no poll \
                                     re-enters this arm), so the SIGTERM-proof sidecar now \
                                     strands the Pod phase-Running until an operator acts: \
                                     `kubectl exec` a `touch` of the marker in the egress \
                                     container, or delete the Pod (forfeiting its logs)"
                                );
                            }
                            return Ok(ExecState::Failed {
                                exit_code: None,
                                class: FailureClass::Infra {
                                    never_started: false,
                                },
                                cause: Some(cause),
                            });
                        }
                        Err(DriveErr::Transient(e)) => {
                            // Logged here because the scheduler re-drives a
                            // transient silently: a drain that can never be
                            // read back otherwise wedges the step to its
                            // backstop with no trace of why (git-bug 021b6bc).
                            tracing::warn!(
                                pod = %handle.0,
                                cause = %e,
                                "workspace settle is transient; re-driving next poll"
                            );
                            return Err(ExecError::Other(format!("workspace: {e}")));
                        }
                    }
                    // The settle (workspace snapshot + artifact harvest) runs in
                    // the egress NATIVE sidecar and patches the durable Pod
                    // annotations that output()/artifacts() read. A native
                    // sidecar does NOT gate the Pod phase, so a workspace Pod
                    // reports its terminal phase the instant the step exits —
                    // BEFORE the settle has patched them, which would let the
                    // scheduler read an empty artifact set exactly once and index
                    // nothing (98ea804 for Succeeded, a28a173 for the step's own
                    // Failed). drive_workspace touches egress-done only AFTER
                    // patching, so the sidecar terminating is the settle-complete
                    // signal: re-read and withhold those two verdicts while their
                    // settle products are outstanding (see `settled_state`).
                    // Every other verdict passes through verbatim so infra
                    // failures are never masked; the scheduler re-polls next tick
                    // and drives settle to done (deterministic, no sleeps).
                    let pod = match pods
                        .get_opt(&handle.0)
                        .await
                        .map_err(|e| ExecError::Other(e.to_string()))?
                    {
                        Some(pod) => pod,
                        None => return Ok(ExecState::Lost),
                    };
                    return Ok(settled_state(
                        &pod,
                        self.artifact_store.is_some(),
                        unix_now_secs(),
                    ));
                }
                // No workspace settle, but the results-egress drain may
                // still be owed (ADR-0042): withhold `Succeeded` until it
                // finished (see `results_draining`), bounded by
                // `results_drain_overdue` (git-bug f02588d).
                Ok(results_settled_state(&pod, unix_now_secs()))
            }
            // The Pod is gone (evicted, GC'd, node lost) — the backend lost it.
            None => Ok(ExecState::Lost),
        }
    }

    /// The step's output workspace: the CAS root ingested at egress — pruned to
    /// the step's declared `outputs:` paths when it has any (ADR-0007) — recorded
    /// as a Pod annotation (durable with the Pod across restarts).
    async fn output(&self, handle: &ExecHandle) -> Result<Option<String>, ExecError> {
        if self.workspace_cas.is_none() {
            return Ok(None);
        }
        let pods = self.pods()?;
        let pod = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Ok(pod.and_then(|p| {
            p.metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get(ANNOTATION_WS_ROOT))
                .filter(|v| !v.is_empty())
                .cloned()
        }))
    }

    /// The published snapshot's content identity (ADR-0061 s8), from the sibling
    /// Pod annotation the drain leg wrote in the same patch as the root.
    async fn output_identity(&self, handle: &ExecHandle) -> Result<Option<String>, ExecError> {
        if self.workspace_cas.is_none() {
            return Ok(None);
        }
        let pods = self.pods()?;
        let pod = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Ok(pod.and_then(|p| {
            p.metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get(ANNOTATION_WS_IDENTITY))
                .filter(|v| !v.is_empty())
                .cloned()
        }))
    }

    /// The step's cache saves (ADR-0065 s1): the launch-stamped key plus the
    /// drain-reported dir → subtree-root map, both off Pod annotations
    /// (durable with the Pod across restarts, so an adopted Pod's settle
    /// upserts under the same key). `None` when either half is absent — a
    /// step with no cache, a disabled key, or a drain that saved nothing.
    async fn cache_saves(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::CacheSaves>, ExecError> {
        if self.workspace_cas.is_none() {
            return Ok(None);
        }
        let pods = self.pods()?;
        let pod = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Ok(pod.and_then(|p| {
            let annotations = p.metadata.annotations.as_ref()?;
            let key = annotations
                .get(ANNOTATION_CACHE_KEY)
                .filter(|v| !v.is_empty())?
                .clone();
            let roots: std::collections::BTreeMap<String, String> =
                serde_json::from_str(annotations.get(ANNOTATION_CACHE_ROOTS)?).ok()?;
            if roots.is_empty() {
                return None;
            }
            Some(scarab_engine::CacheSaves { key, roots })
        }))
    }

    /// The fan-in collision summary the fetch init container left in its
    /// termination message (ticket 2e1a458), parsed back into the engine's
    /// [`scarab_engine::ProvisioningReport`]. Best-effort BY CONTRACT: Pod
    /// gone ⇒ `None`; message absent (a single-root fetch writes none, and so
    /// do old wsfetch images) ⇒ `None`; malformed where a summary was
    /// expected (kubelet truncation, garbage) ⇒ `None` + a warn — collision
    /// evidence must never fail a settle that would otherwise succeed.
    async fn gate_refusal(
        &self,
        _gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        Ok(None)
    }

    /// Delete the per-Pod Secrets of `handle`'s unit by name, never reading
    /// them: the names this version writes and the names an earlier version
    /// wrote. The forge tokens to revoke come from the value ledger. A
    /// failed delete is logged; the owner reference still removes the Secret
    /// with its Pod.
    async fn delete_unit_secrets(&self, handle: &ExecHandle) -> Result<(), ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        for name in unit_secret_names(&handle.0) {
            match secrets.delete(&name, &DeleteParams::default()).await {
                Ok(_) => {}
                Err(kube::Error::Api(ae)) if ae.code == 404 => {}
                Err(e) => tracing::warn!(
                    unit = %handle.0,
                    secret = %name,
                    error = %e,
                    "deleting a unit Secret failed; it is removed with its Pod"
                ),
            }
        }
        Ok(())
    }

    async fn log_source_state(&self, src: &LogSourceRef) -> Result<LogSourceState, ExecError> {
        let (pod, container, restartable) = match src {
            LogSourceRef::Step(step) => (pod_name(step), STEP_CONTAINER.to_string(), false),
            LogSourceRef::Sidecar { step, container } => (pod_name(step), container.clone(), true),
            LogSourceRef::Service(handle) => {
                (handle.0.clone(), SERVICE_POD_CONTAINER.to_string(), true)
            }
        };
        let found = self
            .pods()?
            .get_opt(&pod)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Ok(match found {
            None => LogSourceState::Gone,
            Some(p) => container_log_state(&p, &container, restartable),
        })
    }

    async fn infra_condition(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<InfraCondition>, ExecError> {
        let pods = self.pods()?;
        let Some(pod) = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?
        else {
            // A Pod that is gone is not a condition — the step either finished
            // or was torn down, and `poll` owns that verdict.
            return Ok(None);
        };
        let Some(condition) = pod_infra_condition(&pod) else {
            return Ok(None);
        };
        // The Pod's own status often carries the reason but no message —
        // `Unschedulable` with nothing after the colon, `ContainerCreating`
        // forever. The sentence an operator needs is then only in the Event
        // stream (`FailedScheduling` enumerating the nodes, `FailedMount`
        // naming the volume), which is what `kubectl describe` reads and the
        // Pod object does not carry.
        //
        // Strictly best-effort, and deliberately not fatal: the Role may not
        // grant `list` on events, events are TTL'd out after an hour, and a
        // condition with no message still beats no condition at all.
        if condition.message.is_some() {
            return Ok(Some(condition));
        }
        let scheduled_at = pod_scheduled_at(&pod);
        Ok(Some(
            match self.pod_warning_event(&handle.0, scheduled_at).await {
                Ok(Some(message)) => InfraCondition {
                    message: Some(message),
                    ..condition
                },
                Ok(None) => condition,
                Err(e) => {
                    tracing::debug!(
                        pod = %handle.0, error = %e,
                        "could not read Pod events for the infra condition; \
                         reporting the Pod-derived reason alone"
                    );
                    condition
                }
            },
        ))
    }

    /// The results-egress sidecar's failed delivery ([`pod_results_delivery_failure`],
    /// git-bug `0cb5895`), read from the Pod at settle. Pod gone ⇒ `None`:
    /// nothing proves the delivery failed, so the author-facing reason stands.
    async fn results_delivery_failure(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<String>, ExecError> {
        let pods = self.pods()?;
        let pod = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        // A Pod already gone cannot say whether its sidecar delivered:
        // "could not check", never "delivered" (which would blame the author).
        let pod = pod.ok_or_else(|| {
            ExecError::Other(format!("the step's Pod `{}` is already gone", handle.0))
        })?;
        Ok(pod_results_delivery_failure(&pod, unix_now_secs()))
    }

    async fn workspace_provisioning(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, ExecError> {
        if self.workspace_cas.is_none() {
            return Ok(None);
        }
        let pods = self.pods()?;
        let pod = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        let Some(pod) = pod else { return Ok(None) };
        let Some(t) = workspace_fetch_terminated(&pod) else {
            return Ok(None);
        };
        let Some(message) = t.message.as_deref().filter(|m| !m.trim().is_empty()) else {
            return Ok(None);
        };
        match scarab_workspace_client::parse_termination_summary(message) {
            Some(summary) => Ok(Some(scarab_engine::ProvisioningReport {
                collisions: summary.collisions,
                sample: summary
                    .sample
                    .into_iter()
                    .map(|s| scarab_engine::ProvisioningCollision {
                        path: s.p,
                        winner: s.w,
                        loser: s.l,
                    })
                    .collect(),
            })),
            None => {
                // An exit-5 cause is deliberately plain text (not a summary),
                // and an old image writes nothing — only a SUCCEEDED fetch
                // whose message does not parse is worth a warn.
                if t.exit_code == 0 {
                    tracing::warn!(
                        pod = %handle.0,
                        "unparseable workspace fetch termination summary — \
                         fan-in collision evidence dropped for this attempt"
                    );
                }
                Ok(None)
            }
        }
    }

    /// The artifacts the step published (ADR-0052), from the Pod annotation
    /// the harvest recorded (durable with the Pod across restarts).
    async fn artifacts(
        &self,
        handle: &ExecHandle,
    ) -> Result<Vec<scarab_engine::ArtifactMeta>, ExecError> {
        if self.artifact_store.is_none() {
            return Ok(Vec::new());
        }
        let pods = self.pods()?;
        let pod = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Ok(pod
            .and_then(|p| {
                p.metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get(ANNOTATION_ARTIFACTS))
                    .and_then(|v| serde_json::from_str(v).ok())
            })
            .unwrap_or_default())
    }

    async fn cancel(&self, handle: &ExecHandle) -> Result<(), ExecError> {
        let pods = self.pods()?;
        // Graceful: SIGTERM, then SIGKILL after the grace period (ADR-0020).
        let params = DeleteParams {
            grace_period_seconds: Some(CANCEL_GRACE_SECS as u32),
            ..DeleteParams::default()
        };
        match pods.delete(&handle.0, &params).await {
            Ok(_) => Ok(()),
            // Already gone is success for cancel.
            Err(kube::Error::Api(ae)) if ae.code == 404 => Ok(()),
            Err(e) => Err(ExecError::Other(e.to_string())),
        }
    }

    /// The deterministic fence-named Pod (`pod_name`) — the Pod a launch
    /// creates or adopts, whether or not that launch returned `Ok`.
    fn unit_handle(&self, step: &StepRun) -> Option<ExecHandle> {
        Some(ExecHandle(pod_name(step)))
    }

    /// Gone = the Pod object no longer exists. A deleted Pod keeps running
    /// through its termination grace (up to `CANCEL_GRACE_SECS`) with a
    /// `deletionTimestamp` set — still acting on whatever it deploys to — so
    /// "delete accepted" is not "torn down" (git-bug f22056d).
    async fn torn_down(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        let pods = self.pods()?;
        pods.get_opt(&handle.0)
            .await
            .map(|pod| pod.is_none())
            .map_err(|e| ExecError::Other(e.to_string()))
    }

    // `results` intentionally uses the port default (empty): on k8s the egress
    // **sidecar** (see `build_pod`/`egress_sidecar`, ADR-0042) writes results
    // straight to Postgres via the fence-scoped results API, so the orchestrator
    // reads them from the store — not back through this method. (A
    // `restartPolicy: Never` Pod is gone after completion and the log stream is
    // best-effort, so post-hoc scraping is not an option; hence the sidecar.)
    // `poll` withholds `Succeeded` until that sidecar has terminated
    // (`results_draining`), so the store holds the results before the
    // orchestrator reads them on the terminal verdict.

    /// Open a live tail of the step Pod's stdout/stderr via the k8s log endpoint
    /// (ADR-0013): `follow: true` on the deterministic `{run, step, attempt}` Pod,
    /// pinned to the `step` container so the egress sidecar's output never mixes
    /// in. The control plane drains the returned [`LogChunks`] into the log
    /// pipeline. Best-effort: if the Pod's log is not yet available (still Pending,
    /// container not started) this errors and the caller retries on a later tick.
    async fn log_stream(
        &self,
        step: &StepRun,
        from: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        let LogFrom::Start = from;
        self.open_ledger_log(&pod_name(step), STEP_CONTAINER).await
    }

    /// Open a live tail of ONE of the step Pod's sidecar containers (ADR-0058
    /// evidence) — identical to [`log_stream`](Self::log_stream) but pinned to
    /// `container` (a `service-{i}` sidecar) instead of the main `step` container,
    /// so a step's sidecar output is captured as its own stream. Same
    /// deterministic `{run, step, attempt}` Pod (`pod_name`); best-effort like the
    /// step tail (a Pod/container not yet started errors and is retried later).
    async fn sidecar_log_stream(
        &self,
        step: &StepRun,
        container: &str,
        from: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        let LogFrom::Start = from;
        self.open_ledger_log(&pod_name(step), container).await
    }

    /// Provision a shared service (ADR-0058): create the service Pod, the cluster
    /// DNS Service, and the opt-in-scoped NetworkPolicy. Idempotent — a 409 on any
    /// object means a prior launch created it, so we adopt rather than fail. The
    /// handle is the service Pod name (what readiness/teardown address).
    ///
    /// NOTE: this executor uses ONE fixed namespace for every Take (there is no
    /// namespace-per-Take substrate here). Per-Take isolation is therefore carried
    /// by the resource NAME: `service_resource_name` folds the `take`, so a
    /// Rerun's fresh instance is a distinct Pod/NetworkPolicy that never collides
    /// with the prior Take's still-terminating one. The durable per-Take instancing
    /// is mirrored at the engine layer (`RunService` keyed `{run, take}`).
    async fn launch_service(
        &self,
        run: &RunId,
        take: i64,
        name: &str,
        spec: &scarab_pipeline::ServiceSpec,
    ) -> Result<ExecHandle, ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let pods: Api<Pod> = Api::namespaced(client.clone(), &self.namespace);
        let services: Api<Service> = Api::namespaced(client.clone(), &self.namespace);
        let netpols: Api<NetworkPolicy> = Api::namespaced(client, &self.namespace);

        // Take-scope the Pod / NetworkPolicy so a Rerun's fresh Take never collides
        // with the prior (still-terminating) Take in this single-namespace executor
        // (see `service_resource_name`). The k8s Service keeps the stable declared
        // DNS name (`<name>:<port>`) — it is deliberately NOT Take-scoped, and its
        // `{run, name}` selector converges on whichever Take's Pod is currently
        // live as the stale one drains.
        let pod = build_service_pod(&run.0, name, take, &self.namespace, spec);
        let handle = pod.metadata.name.clone().unwrap_or_default();
        // Ignore 409 (adopt existing) on every object — launch is idempotent.
        // A denial by the step Pod admission policy is the service's
        // `Refused`, with the policy's reason (git-bug 07f0de3).
        let created = pods.create(&PostParams::default(), &pod).await;
        if let Some(refused) = created.as_ref().err().and_then(admission_policy_refusal) {
            return Err(refused);
        }
        adopt_conflict(created)?;
        adopt_conflict(
            services
                .create(
                    &PostParams::default(),
                    &build_service(&run.0, name, &self.namespace, &spec.ports),
                )
                .await,
        )?;
        adopt_conflict(
            netpols
                .create(
                    &PostParams::default(),
                    &build_network_policy(&run.0, name, take, &self.namespace, &spec.ports),
                )
                .await,
        )?;
        Ok(ExecHandle(handle))
    }

    /// A shared service is ready when its Pod reports the `Ready` condition
    /// `True` (its readiness probe has passed) — the readiness-gate signal.
    async fn service_ready(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        let pods = self.pods()?;
        let Some(pod) = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?
        else {
            return Ok(false);
        };
        let ready = pod
            .status
            .and_then(|s| s.conditions)
            .map(|cs| cs.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
            .unwrap_or(false);
        Ok(ready)
    }

    /// Tear down a shared service's Pod, Service, and NetworkPolicy (ADR-0058).
    /// Idempotent: a 404 (already gone) is success. The Service and NetworkPolicy
    /// share the Pod's resource name except the Service, which is named for the
    /// declared service — recovered from the Pod's `scarab.io/service` label.
    async fn teardown_service(&self, handle: &ExecHandle) -> Result<(), ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let pods: Api<Pod> = Api::namespaced(client.clone(), &self.namespace);
        let netpols: Api<NetworkPolicy> = Api::namespaced(client.clone(), &self.namespace);
        let services: Api<Service> = Api::namespaced(client, &self.namespace);
        let dp = DeleteParams::default();
        // Recover the declared service name (the Service object's name) from the
        // Pod label before deleting the Pod.
        let svc_name = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?
            .and_then(|p| p.metadata.labels)
            .and_then(|l| l.get("scarab.io/service").cloned());
        ignore_missing(pods.delete(&handle.0, &dp).await)?;
        ignore_missing(netpols.delete(&handle.0, &dp).await)?;
        if let Some(sn) = svc_name {
            ignore_missing(services.delete(&sn, &dp).await)?;
        }
        Ok(())
    }

    /// Best-effort live tail of a shared service's Pod logs (ADR-0058 evidence):
    /// the service Pod's `service` container, `follow: true` — the same k8s log
    /// machinery step logs use ([`log_stream`](Self::log_stream)), addressed by
    /// the launch `handle` (the service Pod name). Errors (Pod still Pending / no
    /// log yet) are the caller's to retry; the tail is never load-bearing.
    async fn service_log_stream(
        &self,
        handle: &ExecHandle,
        from: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        let LogFrom::Start = from;
        self.open_ledger_log(&handle.0, SERVICE_POD_CONTAINER).await
    }
}

/// A [`LogChunks`] over a k8s Pod's followed log stream. Wraps kube's
/// `AsyncBufRead` and reads it in [`LOG_CHUNK_BYTES`]-sized bites; an empty read
/// is end-of-stream (the followed Pod finished and the API closed the log).
struct PodLogChunks {
    reader: std::pin::Pin<Box<dyn AsyncBufRead + Send>>,
}

#[async_trait]
impl LogChunks for PodLogChunks {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ExecError> {
        let mut buf = vec![0u8; LOG_CHUNK_BYTES];
        let n = self
            .reader
            .read(&mut buf)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        if n == 0 {
            return Ok(None);
        }
        buf.truncate(n);
        Ok(Some(buf))
    }
}

// ---------------------------------------------------------------------------
// Leftover collection (git-bug 986542a)
// ---------------------------------------------------------------------------

/// The label every object this executor creates carries, as a list selector.
pub const MANAGED_BY_SELECTOR: &str = "app.kubernetes.io/managed-by=scarab";

/// The kinds of object a finished Run can leave in the step namespace: step,
/// debug and shared-service Pods, and a shared service's Service and
/// NetworkPolicy (ADR-0058). Per-Pod Secrets are not listed: each one is
/// owner-referenced to its Pod, so Kubernetes deletes it with the Pod.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManagedKind {
    Pod,
    Service,
    NetworkPolicy,
}

impl ManagedKind {
    pub const ALL: [ManagedKind; 3] = [
        ManagedKind::Pod,
        ManagedKind::Service,
        ManagedKind::NetworkPolicy,
    ];
}

/// One object found by [`K8sExecutor::list_managed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedObject {
    pub kind: ManagedKind,
    pub name: String,
    pub labels: std::collections::BTreeMap<String, String>,
    /// A Pod in phase `Pending` or `Running` (or with no phase yet). Always
    /// false for a Service or NetworkPolicy.
    pub active: bool,
}

/// One page of [`K8sExecutor::list_managed`]; `continue_token` is `None` on
/// the last page.
#[derive(Debug, Clone, Default)]
pub struct ManagedPage {
    pub objects: Vec<ManagedObject>,
    pub continue_token: Option<String>,
}

/// The `scarab.io/run` label value this executor stamps for `run`. Lossy for
/// an id that is not already a lowercase DNS label of at most 63 characters;
/// every id the server mints (a UUID string) maps to itself.
pub fn run_label_value(run: &RunId) -> String {
    sanitize_label(&run.0)
}

impl K8sExecutor {
    /// One page of the objects of `kind` in the step namespace that carry
    /// [`MANAGED_BY_SELECTOR`]. Pass the previous page's `continue_token` to
    /// read the next.
    pub async fn list_managed(
        &self,
        kind: ManagedKind,
        continue_token: Option<String>,
        limit: u32,
    ) -> Result<ManagedPage, ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let mut params = kube::api::ListParams::default()
            .labels(MANAGED_BY_SELECTOR)
            .limit(limit);
        if let Some(token) = continue_token {
            params = params.continue_token(&token);
        }
        let err = |e: kube::Error| ExecError::Other(e.to_string());
        let labels_of = |meta: &ObjectMeta| meta.labels.clone().unwrap_or_default();
        Ok(match kind {
            ManagedKind::Pod => {
                let list = Api::<Pod>::namespaced(client, &self.namespace)
                    .list(&params)
                    .await
                    .map_err(err)?;
                ManagedPage {
                    continue_token: list.metadata.continue_.filter(|t| !t.is_empty()),
                    objects: list
                        .items
                        .into_iter()
                        .map(|p| ManagedObject {
                            kind,
                            name: p.metadata.name.clone().unwrap_or_default(),
                            labels: labels_of(&p.metadata),
                            active: !matches!(
                                p.status.as_ref().and_then(|s| s.phase.as_deref()),
                                Some("Succeeded" | "Failed")
                            ),
                        })
                        .collect(),
                }
            }
            ManagedKind::Service => {
                let list = Api::<Service>::namespaced(client, &self.namespace)
                    .list(&params)
                    .await
                    .map_err(err)?;
                ManagedPage {
                    continue_token: list.metadata.continue_.filter(|t| !t.is_empty()),
                    objects: list
                        .items
                        .into_iter()
                        .map(|s| ManagedObject {
                            kind,
                            name: s.metadata.name.clone().unwrap_or_default(),
                            labels: labels_of(&s.metadata),
                            active: false,
                        })
                        .collect(),
                }
            }
            ManagedKind::NetworkPolicy => {
                let list = Api::<NetworkPolicy>::namespaced(client, &self.namespace)
                    .list(&params)
                    .await
                    .map_err(err)?;
                ManagedPage {
                    continue_token: list.metadata.continue_.filter(|t| !t.is_empty()),
                    objects: list
                        .items
                        .into_iter()
                        .map(|n| ManagedObject {
                            kind,
                            name: n.metadata.name.clone().unwrap_or_default(),
                            labels: labels_of(&n.metadata),
                            active: false,
                        })
                        .collect(),
                }
            }
        })
    }

    /// Delete one object of `kind` from the step namespace. Already gone is
    /// success. A Pod's owner-referenced Secrets go with it.
    pub async fn delete_managed(&self, kind: ManagedKind, name: &str) -> Result<(), ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let dp = DeleteParams::default();
        match kind {
            ManagedKind::Pod => ignore_missing(
                Api::<Pod>::namespaced(client, &self.namespace)
                    .delete(name, &dp)
                    .await,
            ),
            ManagedKind::Service => ignore_missing(
                Api::<Service>::namespaced(client, &self.namespace)
                    .delete(name, &dp)
                    .await,
            ),
            ManagedKind::NetworkPolicy => ignore_missing(
                Api::<NetworkPolicy>::namespaced(client, &self.namespace)
                    .delete(name, &dp)
                    .await,
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-testable without a cluster)
// ---------------------------------------------------------------------------

/// Deterministic Pod name for a step's fence `{run, step, attempt}`. Because it
/// is a pure function of the fence, the same step always maps to the same Pod
/// name across process restarts — which is what makes `launch` re-attach rather
/// than relaunch. A short content hash keeps distinct fences from colliding
/// after DNS-1123 sanitisation, and the whole thing stays within 63 chars.
// ── Debug shell: interactive attach (the debug surface) ────────────────────

/// A live interactive attach to a running step's container: an interactive
/// `sh` with a TTY, for the operator to bridge to a client terminal. Only a
/// *running* step has a live Pod to attach to — step Pods are
/// `restartPolicy: Never` and gone once the step ends.
pub struct AttachIo {
    /// Combined program output (a TTY merges stdout + stderr).
    pub output: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    /// The shell's stdin — client keystrokes go here.
    pub input: std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>>,
    /// Keeps the underlying attached process (and its connection task) alive as
    /// long as the caller holds the IO. Opaque so callers need no `kube` types.
    pub _process: Box<dyn std::any::Any + Send>,
}

/// Opens an interactive shell into a *running* step's container — the debug
/// surface. Backends that can't exec return [`ExecError::Unavailable`].
#[async_trait]
pub trait StepAttacher: Send + Sync {
    async fn attach(&self, step: &StepRun) -> Result<AttachIo, ExecError>;
}

impl K8sExecutor {
    /// Open an interactive `sh` (TTY) in `pod`'s step container — the shared
    /// primitive behind both live-attach and debug-pod. A TTY multiplexes
    /// stderr into stdout, so stderr must be off.
    async fn attach_pod(&self, pod: &str) -> Result<AttachIo, ExecError> {
        let pods = self.stream_pods()?;
        let params = AttachParams::default()
            .container(STEP_CONTAINER)
            .stdin(true)
            .stdout(true)
            .stderr(false)
            .tty(true);
        let mut proc = pods
            .exec(pod, ["sh"], &params)
            .await
            .map_err(|e| ExecError::Other(format!("attach to {pod}: {e}")))?;
        let output = proc
            .stdout()
            .ok_or_else(|| ExecError::Other("attach: no stdout stream".into()))?;
        let input = proc
            .stdin()
            .ok_or_else(|| ExecError::Other("attach: no stdin stream".into()))?;
        Ok(AttachIo {
            output: Box::pin(output),
            input: Box::pin(input),
            _process: Box::new(proc),
        })
    }

    /// Poll until `container` (init or main) reaches a running state, or time out.
    async fn wait_container(
        &self,
        pods: &Api<Pod>,
        pod: &str,
        container: &str,
        is_init: bool,
        timeout_secs: u64,
    ) -> Result<(), ExecError> {
        for _ in 0..(timeout_secs * 5) {
            if let Ok(p) = pods.get(pod).await {
                let running = if is_init {
                    init_container_running(&p, container)
                } else {
                    p.status
                        .as_ref()
                        .and_then(|s| s.container_statuses.as_ref())
                        .map(|cs| {
                            cs.iter().any(|c| {
                                c.name == container
                                    && c.state
                                        .as_ref()
                                        .and_then(|st| st.running.as_ref())
                                        .is_some()
                            })
                        })
                        .unwrap_or(false)
                };
                if running {
                    return Ok(());
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        Err(ExecError::Other(format!(
            "timed out waiting for container {container} in {pod}"
        )))
    }

    fn debug_pod_name(step: &StepRun) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let slug = truncate(&sanitize_dns(&step.step.0), 32);
        let hash = fnv1a(&format!("{}/{}/{nanos}", step.run.0, step.step.0));
        format!("scarab-debug-{slug}-{hash:08x}")
    }
}

#[async_trait]
impl StepAttacher for K8sExecutor {
    async fn attach(&self, step: &StepRun) -> Result<AttachIo, ExecError> {
        self.attach_pod(&pod_name(step)).await
    }
}

/// A created debug pod — an ephemeral shell reproduction of a finished step.
pub struct DebugPod {
    pub name: String,
}

/// Reproduces a *finished* step in a fresh ephemeral Pod — its image, its output
/// workspace snapshot re-materialized at `/workspace` — running `sleep` so an
/// operator can shell in. The debug Pod carries no hardened baseline (it runs as
/// the image's own user, so any image can boot) and is not governed; it's a
/// throwaway. `resources` is the step's own `resources`; the shell gets them
/// the way the step container does, falling back per axis to the operator's
/// `default_resources` (git-bug e8b5967). Placement layers (baseline, profiles,
/// `k8s_overlay`) are not applied, so resources a layer set on the step Pod
/// are not carried over. Backends that can't reproduce return
/// [`ExecError::Unavailable`].
#[async_trait]
pub trait DebugLauncher: Send + Sync {
    async fn launch_debug(
        &self,
        step: &StepRun,
        image: &str,
        resources: &scarab_pipeline::Resources,
        snapshot_root: Option<&str>,
        ttl_secs: u64,
    ) -> Result<DebugPod, ExecError>;
    async fn attach_debug(&self, pod: &str) -> Result<AttachIo, ExecError>;
    async fn teardown_debug(&self, pod: &str) -> Result<(), ExecError>;
}

#[async_trait]
impl DebugLauncher for K8sExecutor {
    async fn launch_debug(
        &self,
        step: &StepRun,
        image: &str,
        resources: &scarab_pipeline::Resources,
        snapshot_root: Option<&str>,
        ttl_secs: u64,
    ) -> Result<DebugPod, ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let pods: Api<Pod> = Api::namespaced(client, &self.namespace);
        let name = Self::debug_pod_name(step);

        let ws_mount = VolumeMount {
            name: WORKSPACE_VOLUME.to_string(),
            mount_path: WORKSPACE_MOUNT_PATH.to_string(),
            ..Default::default()
        };
        // The debug Pod's feed goes through the SAME fetcher as a real Step's
        // (ADR-0061 s3-feed). It used to carry a copy-pasted control-plane feed —
        // its own `cas.materialize` into a tempdir, its own `pack_dir`, its own
        // `tar -xf -` over exec, its own `chmod -R g+rwX` — which is git-bug
        // 64897db: two implementations of one contract, only one of them tested,
        // free to drift on merge order and on the ownership fix-up. There is now
        // one.
        let mut init_containers: Vec<Container> = Vec::new();
        let mut volumes: Vec<Volume> = vec![Volume {
            name: WORKSPACE_VOLUME.to_string(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        }];
        if let Some(root) = snapshot_root {
            // No workspace service ⇒ no way to re-materialise the snapshot, and
            // no fallback (see `workspace_feed_is_satisfiable`). Reporting
            // `Unavailable` is what the old code did when the CAS was unwired; the
            // reason has moved, the verdict has not.
            let fetch = self
                .workspace_fetch
                .as_ref()
                .ok_or(ExecError::Unavailable)?;
            let roots = vec![root.to_string()];
            init_containers.push(workspace_fetch_container(
                &name,
                fetch,
                &roots,
                &[],
                None,
                &ws_mount,
                // A debug Pod has no per-step timeout; the operator default
                // sizes its fetch retry window like a timeout-less step's.
                self.default_step_timeout_secs,
            ));
            volumes.push(workspace_token_volume(&name));
        }
        let pod = build_debug_pod(
            &name,
            &self.namespace,
            step,
            image,
            step_container_resources(resources, &self.placement.default_resources),
            ttl_secs,
            init_containers,
            volumes,
        );
        pods.create(&PostParams::default(), &pod)
            .await
            .map_err(|e| {
                admission_policy_refusal(&e)
                    .unwrap_or_else(|| ExecError::Other(format!("create debug pod: {e}")))
            })?;

        // The token Secret must exist before the kubelet mounts it, but the Pod
        // must exist before the Secret can be owner-referenced to it — the same
        // create-then-provision order every other per-Pod credential uses, and the
        // reason a FailedMount here resolves itself on the kubelet's retry rather
        // than wedging.
        if let (Some(root), Some(fetch)) = (snapshot_root, self.workspace_fetch.as_ref()) {
            let created = pods
                .get_opt(&name)
                .await
                .map_err(|e| ExecError::Other(e.to_string()))?;
            self.put_workspace_token_secret(
                &name,
                created.as_ref(),
                self.mint_debug_workspace_token(fetch, step, root, ttl_secs),
            )
            .await?;
        }

        // Wait for the shell container to be running before we let a client
        // attach. The fetcher is an ordinary init container, so the kubelet will
        // not start this until the workspace is provisioned — the wait that used
        // to be a marker file is now just the container ordering.
        self.wait_container(&pods, &name, STEP_CONTAINER, false, 90)
            .await?;
        Ok(DebugPod { name })
    }

    async fn attach_debug(&self, pod: &str) -> Result<AttachIo, ExecError> {
        self.attach_pod(pod).await
    }

    async fn teardown_debug(&self, pod: &str) -> Result<(), ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let pods: Api<Pod> = Api::namespaced(client, &self.namespace);
        pods.delete(pod, &DeleteParams::default().grace_period(0))
            .await
            .map_err(|e| ExecError::Other(format!("delete debug pod {pod}: {e}")))?;
        Ok(())
    }
}

/// The debug Pod (see [`DebugLauncher`]): `image` running `sleep ttl_secs` at
/// `/workspace` with `shell_resources` (see [`step_container_resources`]), fed
/// by `init_containers` (the workspace fetcher, when there is a snapshot to
/// re-materialise) over `volumes`.
#[allow(clippy::too_many_arguments)]
fn build_debug_pod(
    name: &str,
    namespace: &str,
    step: &StepRun,
    image: &str,
    shell_resources: Option<ResourceRequirements>,
    ttl_secs: u64,
    init_containers: Vec<Container>,
    volumes: Vec<Volume>,
) -> Pod {
    let shell = Container {
        name: STEP_CONTAINER.to_string(),
        image: Some(image.to_string()),
        // Keep the Pod alive so it can be shelled into; TTL-bounded.
        command: Some(vec!["sleep".into(), ttl_secs.to_string()]),
        working_dir: Some(WORKSPACE_MOUNT_PATH.to_string()),
        volume_mounts: Some(vec![VolumeMount {
            name: WORKSPACE_VOLUME.to_string(),
            mount_path: WORKSPACE_MOUNT_PATH.to_string(),
            ..Default::default()
        }]),
        resources: shell_resources,
        ..Default::default()
    };
    let mut pod = Pod {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(namespace.to_string()),
            labels: Some(std::collections::BTreeMap::from([
                (
                    "app.kubernetes.io/managed-by".to_string(),
                    "scarab".to_string(),
                ),
                ("scarab.io/debug".to_string(), "true".to_string()),
                ("scarab.io/run".to_string(), sanitize_label(&step.run.0)),
                ("scarab.io/step".to_string(), sanitize_label(&step.step.0)),
            ])),
            ..Default::default()
        },
        spec: Some(PodSpec {
            restart_policy: Some("Never".to_string()),
            init_containers: (!init_containers.is_empty()).then_some(init_containers),
            containers: vec![shell],
            // No container here calls the Kubernetes API (see
            // [`build_pod`]), so the shell does not get the namespace
            // ServiceAccount's token (git-bug b29cb9b).
            automount_service_account_token: Some(false),
            // Same workspace-ownership contract as a real step Pod: the
            // re-materialized snapshot is owned by `WORKSPACE_GID` and only
            // group-writable, so the debug shell must be in that group or the
            // workspace it was opened to poke at is read-only (b04697f).
            security_context: Some(k8s_openapi::api::core::v1::PodSecurityContext {
                fs_group: Some(WORKSPACE_GID),
                supplemental_groups: Some(vec![WORKSPACE_GID]),
                ..Default::default()
            }),
            volumes: Some(volumes),
            ..Default::default()
        }),
        ..Default::default()
    };
    pass_through_k8s_expansion(&mut pod);
    pod
}

/// Whether the Kubernetes scheduler has placed `pod` on a node.
fn has_node(pod: &Pod) -> bool {
    pod.spec
        .as_ref()
        .and_then(|s| s.node_name.as_deref())
        .is_some_and(|n| !n.is_empty())
}

pub fn pod_name(step: &StepRun) -> String {
    let attempt = step
        .current_attempt()
        .map(|a| a.id.0.as_str())
        .unwrap_or("0");
    pod_name_for(&step.run.0, &step.step.0, attempt)
}

/// The step Pod's name for the fence `{run, step, attempt}`; see [`pod_name`].
fn pod_name_for(run: &str, step: &str, attempt: &str) -> String {
    let fence = format!("{run}/{step}/{attempt}");
    let hash = fnv1a(&fence);
    let slug = truncate(&sanitize_dns(&format!("{step}-{attempt}")), 40);
    // `scarab-` prefix + slug + 8-hex hash; always a valid DNS-1123 label.
    format!("scarab-{slug}-{hash:08x}")
}

/// Where a Step's forge credential is mounted (ADR-0076 §9): a per-Pod k8s
/// Secret volume (tmpfs on the node), read-only, on the Step container only.
/// The token is never in env, a URL or argv.
pub const FORGE_SECRETS_MOUNT_PATH: &str = scarab_pipeline::SECRETS_DIR;
const FORGE_SECRETS_VOLUME: &str = "scarab-forge-token";
/// The file names the token and the username live under. The Pipeline check
/// refuses a Step secret with either name (`RESERVED_SECRET_FILES`), so a
/// Step's own secrets can share the directory.
pub const FORGE_TOKEN_KEY: &str = scarab_pipeline::FORGE_TOKEN_FILE;
pub const FORGE_USERNAME_KEY: &str = scarab_pipeline::FORGE_USERNAME_FILE;
/// The volume carrying a Step's own secrets (ADR-0014) at
/// [`FORGE_SECRETS_MOUNT_PATH`]: the per-Pod `<pod>-secrets` Secret, and the
/// forge credential's Secret beside it when the Step has one (a projected
/// volume, since one path takes one mount).
const STEP_SECRETS_VOLUME: &str = "scarab-secrets";
/// The env var that names the secrets directory, set when it is mounted.
pub const SECRETS_DIR_ENV: &str = "SCARAB_SECRETS";

/// The per-Pod Secret holding a Step's own secret values (ADR-0014).
fn step_secrets_secret_name(pod_name: &str) -> String {
    format!("{pod_name}-v-secrets")
}

/// The volume at [`FORGE_SECRETS_MOUNT_PATH`] for a Step with its own
/// secrets: the `<pod>-secrets` Secret, projected together with the forge
/// credential's Secret when the Step also has one. The Pipeline check keeps
/// the two key sets apart (`RESERVED_SECRET_FILES`).
fn step_secrets_volume(pod_name: &str, with_forge_credential: bool) -> Volume {
    use k8s_openapi::api::core::v1::{ProjectedVolumeSource, SecretProjection, VolumeProjection};
    let project = |secret: String| VolumeProjection {
        secret: Some(SecretProjection {
            name: secret,
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut sources = vec![project(step_secrets_secret_name(pod_name))];
    if with_forge_credential {
        sources.push(project(forge_token_secret_name(pod_name)));
    }
    Volume {
        name: STEP_SECRETS_VOLUME.to_string(),
        projected: Some(ProjectedVolumeSource {
            sources: Some(sources),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The env var `key` of an `env: true` secret: a reference the kubelet
/// resolves from the per-Pod Secret, never the value.
fn step_secret_env(pod_name: &str, key: &str) -> EnvVar {
    use k8s_openapi::api::core::v1::{EnvVarSource, SecretKeySelector};
    EnvVar {
        name: key.to_string(),
        value: None,
        value_from: Some(EnvVarSource {
            secret_key_ref: Some(SecretKeySelector {
                name: step_secrets_secret_name(pod_name),
                key: key.to_string(),
                optional: None,
            }),
            ..Default::default()
        }),
    }
}

/// The per-Pod Secret holding a Step's resolved secret values (ADR-0014),
/// one key per secret. `None` when the launch resolved none (no deploy
/// context, a locked-out Run, or no `secrets:`): then no volume or env var
/// refers to it either.
fn step_secrets_secret(
    pod_name: &str,
    namespace: &str,
    pod: &Pod,
    spec: &StepSpec,
) -> Option<k8s_openapi::api::core::v1::Secret> {
    if spec.resolved_secrets.is_empty() {
        return None;
    }
    Some(k8s_openapi::api::core::v1::Secret {
        metadata: ObjectMeta {
            name: Some(step_secrets_secret_name(pod_name)),
            namespace: Some(namespace.to_string()),
            owner_references: pod.metadata.uid.clone().map(|uid| {
                vec![
                    k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
                        api_version: "v1".into(),
                        kind: "Pod".into(),
                        name: pod_name.to_string(),
                        uid,
                        ..Default::default()
                    },
                ]
            }),
            ..Default::default()
        },
        // `data`, not `stringData`: a value is bytes and reaches the file
        // unchanged.
        data: Some(
            spec.resolved_secrets
                .iter()
                .map(|(k, v)| (k.clone(), k8s_openapi::ByteString(v.clone())))
                .collect(),
        ),
        ..Default::default()
    })
}

/// The in-Pod workspace root (ADR-0007/0008): steps run here; the clone step
/// and every producer write here; the snapshot covers it (incl. `.git`).
pub const WORKSPACE_MOUNT_PATH: &str = "/workspace";
/// The gid that **owns** the workspace: the control plane materializes the CAS
/// tree as its own (65532) uid/gid, so every restored `/workspace` lands owned by
/// this group and is made group-writable at feed time (see `drive_workspace`).
///
/// Membership in this group is therefore the ONLY thing that lets a step write
/// its workspace under the ADR-0039 restricted baseline (all capabilities —
/// including `DAC_OVERRIDE` — are dropped, so even a `run_as_root` uid-0 step is
/// subject to ordinary DAC). Every workspace Pod puts it in `supplementalGroups`
/// so that guarantee is explicit rather than a side effect of `fsGroup`.
const WORKSPACE_GID: i64 = 65532;
/// The uid Scarab's own helper containers run as (ADR-0039: non-root, always).
/// Numerically equal to [`WORKSPACE_GID`] — `docker/wsfetch` and `docker/clone`
/// both create user 65532 with a matching primary group — but they are different
/// concepts, so they are different constants: this one is *who the fetcher is*,
/// that one is *who owns the workspace*.
const WORKSPACE_HELPER_UID: i64 = 65532;
/// The workspace `emptyDir` volume name.
const WORKSPACE_VOLUME: &str = "scarab-workspace";
/// Control-plane→Pod handshake dir (markers only; NEVER part of the snapshot).
const CTL_MOUNT_PATH: &str = "/scarab-ctl";
const CTL_VOLUME: &str = "scarab-ctl";
/// The marker the egress sidecar blocks on, and the one command that sets it.
/// Since ADR-0061 s3-drain the wait side is `scarab-wsfetch hold` — the
/// marker path is compiled into the HELPER binary, not spelled in a Pod
/// command — so the agreement is now cross-crate: `hold` waits on
/// `/scarab-ctl/egress-done` and these functions must keep naming exactly
/// that file (the `egress_release_touches_the_marker_the_sidecar_waits_on`
/// test pins this side's spelling).
fn egress_done_marker() -> String {
    format!("{CTL_MOUNT_PATH}/egress-done")
}
fn egress_release_cmd() -> String {
    format!("touch {}", egress_done_marker())
}
// `WORKSPACE_HELPER_IMAGE` (`busybox:1.36`) lived here: the egress barrier's
// doorstop image. Dead with ADR-0061 s3-drain — the egress container is the
// wsfetch image now (`scarab-wsfetch hold` + the in-Pod `drain`), one knob
// with the fetcher (`SCARAB_WSFETCH_IMAGE` / chart `workspace.fetcherImage`).
/// Names of the workspace helper containers.
const WORKSPACE_INIT_CONTAINER: &str = "scarab-workspace-init";
const WORKSPACE_EGRESS_CONTAINER: &str = "scarab-workspace-egress";

/// The default wsfetch image (ADR-0061) — ONE knob, TWO containers: the
/// s3-feed fetcher init container (a Step's input snapshots) and the s3-drain
/// egress helper (`hold` + the exec'd `drain`) every workspace Pod carries.
/// Overridable via `SCARAB_WSFETCH_IMAGE`; digest-pin in production, as with
/// the other helper images. Rollout order matters: publish this image BEFORE a
/// control plane that execs `drain` (skew fails Attempts as a named Config
/// error — legible, but failing). The old node-driver deletion note is dead
/// (git-bug 0628369, closed as superseded by ADR-0062).
pub const DEFAULT_WSFETCH_IMAGE: &str = "ghcr.io/thulasi-ram/scarab-wsfetch:edge";

/// The volume name carrying the per-Pod workspace-token Secret. Distinct from
/// `FORGE_SECRETS_VOLUME` even though both land on
/// [`workspace_token::WORKSPACE_SECRETS_MOUNT_PATH`]: they are mounted into
/// *different containers* (the token into the fetcher, the forge credential
/// into the step), so neither credential's presence implies the other's.
const WORKSPACE_TOKEN_VOLUME: &str = "scarab-workspace-token";

/// The env var carrying the input **Workspace Snapshot** roots into the fetcher,
/// in merge order. Roots, not workspaces (CONTEXT.md §4.2): the fetcher
/// materialises the mutable Workspace *from* these immutable trees. Must agree
/// with `scarab-wsfetch`'s `ROOTS_ENV`.
const WSFETCH_ROOTS_ENV: &str = "SCARAB_SNAPSHOT_ROOTS";

/// Cache restore hints for the fetcher (ADR-0065 s1): `dir=root,dir=root`.
/// Mirrors `scarab-wsfetch`'s `CACHE_ROOTS_ENV` — a wire contract.
const WSFETCH_CACHE_ROOTS_ENV: &str = "SCARAB_CACHE_ROOTS";
/// The env var telling the fetcher where to build the Workspace.
const WSFETCH_TARGET_ENV: &str = "SCARAB_WORKSPACE_TARGET";

/// How many Step Pods this process has provisioned with the **eager** fetcher.
///
/// Guard #1 of ADR-0061 D2.3's three anti-calcification guards, control-plane
/// half. The fetcher itself prints `mode=eager (…)` into every Step Pod's log,
/// but a one-shot process cannot hold a counter, so the accumulating one lives
/// here — where a `/metrics` scrape or a test can read it and see the stepping
/// stone still being stood on.
static EAGER_FETCH_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Step Pods provisioned by the eager fetcher since process start (ADR-0061
/// s3-feed). This number should go to zero and stay there once the node driver
/// lands; while it climbs, the stepping stone is load-bearing.
pub fn eager_fetch_total() -> u64 {
    EAGER_FETCH_TOTAL.load(std::sync::atomic::Ordering::Relaxed)
}

/// A Step's workspace-token claims.
///
/// `roots` is exactly the Step's declared inputs, so the service can refuse a
/// tree read the Step was never given (`WorkspaceClaims::may_read_tree`) — a
/// compromised Step cannot enumerate other runs' snapshots by asking. The
/// launch-resolved cache restore roots (ADR-0065 s1) ride the separate
/// `cache_roots` claim (git-bug 2a79b73): readable like an input, but
/// best-effort, because a Cache is warm-only on one Depot replica and a
/// replica that cannot walk it must not fail the Step's required reads. Claims
/// only — never `workspace_inputs` itself, which feeds skip-signatures and the
/// fetcher's merge order — and keys never cross the trust boundary.
fn step_token_claims(
    step: &StepRun,
    spec: &StepSpec,
    attempt: String,
    exp: i64,
) -> workspace_token::WorkspaceClaims {
    let cache_roots: Vec<String> = spec
        .cache
        .as_ref()
        .map(|c| c.restore.iter().map(|(_, root)| root.clone()).collect())
        .unwrap_or_default();
    workspace_token::step_claims(
        workspace_token::Fence {
            run: step.run.0.clone(),
            step: step.step.0.clone(),
            attempt,
        },
        exp,
        spec.workspace_inputs.clone(),
    )
    .with_cache_roots(cache_roots)
}

/// The per-Pod Secret carrying the workspace token (owner-referenced to the Pod,
/// so it is garbage-collected with it).
fn workspace_secret_name(pod_name: &str) -> String {
    format!("{pod_name}-workspace")
}

/// Can this Step's workspace actually be provisioned — AND drained?
/// (ADR-0061 s3-feed + s3-drain.)
///
/// `Err` when the workspace flow is on and no workspace service is
/// configured. Until s3-drain this only gated Steps WITH input snapshots (no
/// inputs ⇒ nothing to fetch); the drain widened it to **every** workspace
/// Step, because the egress helper authenticates its in-Pod drain to the
/// Depot with the workspace token — a workspace Pod without a service has a
/// token Secret volume nothing will ever create (FailedMount forever) and a
/// drain with no rendezvous. **Fail-closed, and there is no fallback by
/// design**: the control-plane `kubectl exec` tar tunnels are deleted, not
/// kept for a rainy day (ADR-0061 D2.3 — an eager path is permitted as a
/// temporally ordered replacement, never as a runtime branch). The
/// alternative to failing is a Pod whose `/workspace` is silently empty or
/// whose snapshot silently never publishes — wrong answers, not errors.
///
/// Pure, so the rule is testable without a cluster.
pub fn workspace_feed_is_satisfiable(
    spec: &StepSpec,
    workspace: bool,
    fetch: Option<&WorkspaceFetch>,
) -> Result<(), String> {
    if workspace && fetch.is_none() {
        return Err(format!(
            "this step runs on the workspace flow ({} input snapshot(s)) but no \
             workspace service is configured (ADR-0061): set \
             SCARAB_WORKSPACE_TOKEN_SECRET and SCARAB_WORKSPACE_URL. Refusing to \
             launch a step whose /workspace would be silently empty or whose \
             snapshot could never drain.",
            spec.workspace_inputs.len()
        ));
    }
    Ok(())
}

/// Whether a sandboxed Step may launch (ADR-0018, amendment of 2026-11-12):
/// the sandbox is a fixed Pod shape, so a stored spec that also carries an
/// ADR-0039 grant (`run_as_root`, capabilities, `privileged`) is refused
/// rather than merged, and so is one that names `secrets:`, which would sit
/// in the container that runs with seccomp off beside the registry
/// credential. The compiler refuses both; this covers a spec that reached
/// the executor another way. Not sandboxed: `Ok`.
pub fn sandbox_is_launchable(spec: &StepSpec) -> Result<(), String> {
    let Some(sandbox) = &spec.sandbox else {
        return Ok(());
    };
    if spec.run_as_root
        || spec.run_as_user.is_some()
        || spec.privileged
        || !spec.add_capabilities.is_empty()
    {
        return Err(format!(
            "step refused: `security.sandbox: {}` cannot be combined with `run_as_root`, \
             `run_as_user`, `add_capabilities` or `privileged`",
            sandbox.sandbox.as_str()
        ));
    }
    if !spec.secrets.is_empty() {
        return Err(format!(
            "step refused: a step with `security.sandbox: {}` must not name `secrets:`",
            sandbox.sandbox.as_str()
        ));
    }
    Ok(())
}

/// The fetcher init container (ADR-0061 s3-feed). Its token rides the shared
/// [`workspace_token_volume`], which the caller adds to the Pod exactly once
/// — the egress helper mounts the same volume for the drain (s3-drain).
///
/// Shared by [`build_pod`] and the debug Pod, which is the point: the debug Pod
/// used to carry a **copy-pasted** feed implementation (git-bug `64897db`), so
/// the two could drift on the merge order, the ownership fix-up or the fidelity
/// rules — and only one of them had tests.
///
/// Security posture: the ADR-0039 restricted baseline, pinned to uid 65532. The
/// fetcher holds a credential the untrusted step container never sees, so it gets
/// the same treatment as any other trusted helper: non-root, all capabilities
/// dropped, no privilege escalation, `RuntimeDefault` seccomp.
fn workspace_fetch_container(
    pod_name: &str,
    fetch: &WorkspaceFetch,
    roots: &[String],
    cache_restore: &[(String, String)],
    cache_home_url: Option<&str>,
    ws_mount: &VolumeMount,
    step_timeout_secs: u32,
) -> Container {
    EAGER_FETCH_TOTAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // The other half of guard #1: loud on the control plane too, so an operator
    // reading server logs sees the stepping stone without reading Pod logs.
    tracing::warn!(
        pod = %pod_name,
        inputs = roots.len(),
        image = %fetch.fetcher_image,
        "mode=eager (ADR-0061 s3-feed stepping stone — the node driver replaces this)"
    );
    let mut env = vec![
        env_var(workspace_token::WORKSPACE_URL_ENV, &fetch.url),
        env_var(
            workspace_token::WORKSPACE_TOKEN_FILE_ENV,
            &workspace_token::workspace_token_path(),
        ),
        // Merge order is the LIST order (ADR-0007): later inputs overlay
        // earlier ones, so this join must not be sorted.
        env_var(WSFETCH_ROOTS_ENV, &roots.join(",")),
        env_var(WSFETCH_TARGET_ENV, WORKSPACE_MOUNT_PATH),
        // The step's RESOLVED timeout (ticket e140121) — the SAME number this
        // Pod's `activeDeadlineSeconds` is set to — sizing the fetcher's
        // Depot-outage retry window (clamp(timeout/10, 5s, 60s)). A distinct
        // env name from the server boot knob `SCARAB_STEP_TIMEOUT_SECS`,
        // which means the global DEFAULT deadline, not this step's.
        env_var(
            scarab_workspace_client::STEP_TIMEOUT_ENV,
            &step_timeout_secs.to_string(),
        ),
    ];
    // Transfer byte budget from the memory limit (ticket 16a7768 item 1): the
    // fetch whole-buffers each downloaded blob just as the drain does uploads,
    // so it gets the same cap the same way.
    if let Some(budget) = helper_transfer_budget_bytes(&fetch.helper_resources) {
        env.push(env_var(
            scarab_workspace_client::TRANSFER_BYTE_BUDGET_ENV,
            &budget.to_string(),
        ));
    }
    // Cache restore hints (ADR-0065 s1): `dir=root,dir=root`. Parseable
    // because validation forbids `=`/`,` in dir names; the fetcher restores
    // each AFTER the source, tolerating every failure (a miss is slower and
    // never wrong) and skipping loudly when the source already produced the
    // dir (source wins).
    if !cache_restore.is_empty() {
        let pairs: Vec<String> = cache_restore
            .iter()
            .map(|(dir, root)| format!("{dir}={root}"))
            .collect();
        env.push(env_var(WSFETCH_CACHE_ROOTS_ENV, &pairs.join(",")));
        // The restores read from the Cache's home replica (git-bug 12e2f6b).
        if let Some(url) = cache_home_url {
            env.push(env_var(workspace_token::WORKSPACE_CACHE_URL_ENV, url));
        }
    }
    Container {
        name: WORKSPACE_INIT_CONTAINER.to_string(),
        image: Some(fetch.fetcher_image.clone()),
        // The image's entrypoint IS the fetcher; nothing to override.
        env: Some(env),
        // Operator helper resources (ticket 16a7768 item 1): same knob as the
        // egress helper — both containers wear the wsfetch image and both
        // move the whole workspace. Defaults when unset (git-bug e8b5967).
        resources: Some(helper_resource_requirements(&fetch.helper_resources)),
        volume_mounts: Some(vec![
            ws_mount.clone(),
            VolumeMount {
                name: WORKSPACE_TOKEN_VOLUME.to_string(),
                mount_path: workspace_token::WORKSPACE_SECRETS_MOUNT_PATH.to_string(),
                read_only: Some(true),
                ..Default::default()
            },
        ]),
        security_context: Some(SecurityContext {
            run_as_non_root: Some(true),
            run_as_user: Some(WORKSPACE_HELPER_UID),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_string()]),
                add: None,
            }),
            allow_privilege_escalation: Some(false),
            privileged: Some(false),
            seccomp_profile: Some(SeccompProfile {
                type_: "RuntimeDefault".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The tmpfs Secret volume carrying the per-Pod workspace token. ONE
/// definition, because two containers now mount it — the fetcher (when there
/// are inputs) and the egress helper (always, for the drain) — and the debug
/// Pod reuses it too.
fn workspace_token_volume(pod_name: &str) -> Volume {
    Volume {
        name: WORKSPACE_TOKEN_VOLUME.to_string(),
        secret: Some(k8s_openapi::api::core::v1::SecretVolumeSource {
            secret_name: Some(workspace_secret_name(pod_name)),
            ..Default::default()
        }),
        ..Default::default()
    }
}
/// Pod annotations: the input CAS roots (set at build, read at feed time so a
/// resumed control plane needs no in-memory state) and the ingested output
/// root (patched after egress; `Executor::output` reads it — durable with the
/// Pod across control-plane restarts).
const ANNOTATION_WS_INPUTS: &str = "scarab.io/workspace-inputs";
/// The Pod annotation carrying the harvested artifacts' metadata (ADR-0052) —
/// JSON `[{name,size,content_type,object_key}]`, durable with the Pod.
const ANNOTATION_ARTIFACTS: &str = "scarab.io/artifacts";
/// The Pod annotation carrying the step's artifact publication globs.
const ANNOTATION_ARTIFACT_GLOBS: &str = "scarab.io/artifact-globs";
/// Where a step publishes artifacts of record (ADR-0008/0052 convention).
pub const ARTIFACTS_MOUNT_PATH: &str = "/scarab/artifacts";
const ARTIFACTS_VOLUME: &str = "scarab-artifacts";
const ANNOTATION_WS_ROOT: &str = "scarab.io/workspace-root";
/// The Pod annotation carrying the published snapshot's **content identity**
/// (ADR-0061 s8): the merkle fold with mtimes dropped — *what* the workspace
/// holds, as against `ANNOTATION_WS_ROOT`'s *where the bytes are*. This is what
/// restart invalidation compares, and the two are separate because a tree hash
/// moves with every file's mtime, so a re-run can never reproduce its own root
/// (git-bug `945b1f4`). Empty when the store computed none.
const ANNOTATION_WS_IDENTITY: &str = "scarab.io/snapshot-identity";
/// The Pod annotation carrying the step's authored `outputs:` paths (ADR-0007),
/// comma-separated. Absent/empty = publish the whole workspace. Read at egress,
/// so an adopted Pod prunes identically with no in-memory state.
const ANNOTATION_WS_OUTPUTS: &str = "scarab.io/workspace-outputs";
/// The launch-resolved cache KEY (ADR-0065 s1), written at Pod creation.
/// Evidence + transport for the settle-side upsert: `cache_saves` reads it
/// back, so an adopted Pod records under the same key after a control-plane
/// restart without recomputing anything.
const ANNOTATION_CACHE_KEY: &str = "scarab.io/cache-key";
/// The authored cache dirs (csv), written at Pod creation — the drain argv's
/// transport, exactly like [`ANNOTATION_WS_OUTPUTS`]: the annotation is the
/// truth, the exec argv only carries it, so an adopted Pod drains identically.
const ANNOTATION_CACHE_DIRS: &str = "scarab.io/cache-dirs";
/// The drain-reported cache saves (JSON `{dir: subtree_root}`), patched by
/// the drain leg in the same patch as the root — what `cache_saves` reports
/// to the scheduler for the best-effort mapping upsert.
const ANNOTATION_CACHE_ROOTS: &str = "scarab.io/cache-roots";
/// The Pod annotation recording (epoch ms) the FIRST time this Pod's workspace
/// drain failed against the Depot (ADR-0064 control-plane half, ticket
/// 4cf03d7). Written once, only if absent — it anchors the wall-clock bound in
/// [`drain_failure_verdict`], so a Depot outage escalates to
/// [`DriveErr::EvidenceLost`] after [`WS_DRAIN_ESCALATION_MS`] instead of
/// grinding until the step-budget timeout. Durable with the Pod, so a
/// control-plane restart mid-outage neither resets nor loses the clock. Only
/// drain-leg failures (ingest / prune / record against the Depot) touch it;
/// artifact-harvest failures keep their own transient loop.
const ANNOTATION_WS_DRAIN_FIRST_FAILURE: &str = "scarab.dev/ws-drain-first-failure-ms";
/// How long the drain may keep failing transiently before the Attempt is
/// failed as [`DriveErr::EvidenceLost`]: 5 minutes. Chosen to be longer than a
/// Depot helm rollout (a routine deploy must never fail Attempts) and far
/// shorter than a step budget (the default is an hour — the architect's ruling
/// on 4cf03d7 is that a Depot outage fails Attempts PROMPTLY and LEGIBLY,
/// never disguised as a step timeout).
const WS_DRAIN_ESCALATION_MS: i64 = 5 * 60 * 1000;
/// Grace period for workspace Pods: the egress sidecar ignores SIGTERM and
/// waits for the control plane to snapshot `/workspace`, bounded by this.
const WORKSPACE_TERMINATION_GRACE_SECS: i64 = 600;

/// The global default step deadline in seconds (ADR-0047): mandatory, so a
/// hung Pod can never wedge a run forever. Overridable per step (`timeout:`)
/// and globally (`SCARAB_STEP_TIMEOUT_SECS`).
pub const DEFAULT_STEP_TIMEOUT_SECS: u32 = 3_600;

/// Absolute in-Pod path of the shared results directory (ADR-0008/0042). The
/// step writes `<name>.json` files here; the egress sidecar reads them.
const RESULTS_MOUNT_PATH: &str = "/scarab/results";
/// Name of the shared `emptyDir` between the step and the egress sidecar.
const RESULTS_VOLUME: &str = "scarab-results";

/// Build the bare Pod for a step: one container running `spec`, restartPolicy
/// Never, with the fence injected as env vars for cooperating idempotency
/// (ADR-0021) and labels for observability. When `egress` is set, also mounts a
/// shared results volume and adds the trusted results-egress **sidecar**
/// (ADR-0042) — a native sidecar (an `initContainer` with `restartPolicy: Always`)
/// that drains `/scarab/results` to the fence-scoped results API after the step
/// exits. The untrusted step container never holds the token; only the sidecar does.
///
/// `fetch` is the ADR-0061 workspace service. When the workspace flow is on and
/// the Step has input snapshots, it becomes the `scarab-workspace-init` fetcher
/// container. **Precondition:** if `workspace` is true and
/// `spec.workspace_inputs` is non-empty, `fetch` must be `Some` — see
/// [`workspace_feed_is_satisfiable`], which `launch` calls before it ever gets
/// here. Passing `None` anyway builds a Pod with no feed at all, which is why
/// the check is at the launch site and not buried in this assembly.
#[allow(clippy::too_many_arguments)] // the one Pod-assembly point; splitting hides the shape
pub fn build_pod(
    name: &str,
    namespace: &str,
    step: &StepRun,
    spec: &StepSpec,
    egress: Option<&ResultsEgress>,
    default_timeout_secs: u32,
    workspace: bool,
    fetch: Option<&WorkspaceFetch>,
) -> Pod {
    debug_assert!(
        !(workspace && fetch.is_none()),
        "ADR-0061: every workspace Step needs a workspace service (the feed \
         when it has inputs, the drain always); workspace_feed_is_satisfiable() \
         must gate this"
    );
    let attempt = step
        .current_attempt()
        .map(|a| a.id.0.clone())
        .unwrap_or_else(|| "0".to_string());

    let mut env: Vec<EnvVar> = spec
        .env
        .iter()
        .map(|(k, v)| EnvVar {
            name: k.clone(),
            value: Some(v.clone()),
            value_from: None,
        })
        .collect();
    // Fence env vars: hand each Attempt its monotonic {run, step, attempt} token.
    for (k, v) in [
        ("SCARAB_RUN", step.run.0.clone()),
        ("SCARAB_STEP", step.step.0.clone()),
        ("SCARAB_ATTEMPT", attempt.clone()),
    ] {
        env.push(EnvVar {
            name: k.to_string(),
            value: Some(v),
            value_from: None,
        });
    }
    // With egress, tell the step where to write results (ADR-0008 convention).
    if egress.is_some() {
        env.push(EnvVar {
            name: "SCARAB_RESULTS".to_string(),
            value: Some(RESULTS_MOUNT_PATH.to_string()),
            value_from: None,
        });
    }

    let results_mount = egress.map(|_| VolumeMount {
        name: RESULTS_VOLUME.to_string(),
        mount_path: RESULTS_MOUNT_PATH.to_string(),
        ..Default::default()
    });

    // Workspace machinery (ADR-0029/0045): the shared /workspace emptyDir the
    // step runs in, plus the control handshake dir (markers only — never part
    // of the snapshot).
    let workspace_mount = workspace.then(|| VolumeMount {
        name: WORKSPACE_VOLUME.to_string(),
        mount_path: WORKSPACE_MOUNT_PATH.to_string(),
        ..Default::default()
    });
    let ctl_mount = workspace.then(|| VolumeMount {
        name: CTL_VOLUME.to_string(),
        mount_path: CTL_MOUNT_PATH.to_string(),
        ..Default::default()
    });

    // Artifacts of record (ADR-0052): an emptyDir the step publishes into,
    // harvested post-step by the control plane via the workspace egress leg
    // (so it exists only when the workspace flow is on).
    let artifacts_mount = workspace.then(|| VolumeMount {
        name: ARTIFACTS_VOLUME.to_string(),
        mount_path: ARTIFACTS_MOUNT_PATH.to_string(),
        ..Default::default()
    });
    if workspace {
        env.push(EnvVar {
            name: "SCARAB_ARTIFACTS".to_string(),
            value: Some(ARTIFACTS_MOUNT_PATH.to_string()),
            value_from: None,
        });
        // The clone step provisions `/workspace` as its own (non-root) uid, but
        // downstream steps run as whatever uid their image/grant dictates — often
        // a different one. Since git 2.35.2 (CVE-2022-24765) git refuses a repo
        // whose worktree is owned by another uid ("detected dubious ownership"),
        // which would make every git command in a consuming step fail unless the
        // author remembered a `safe.directory` incantation. The workspace is
        // executor-provisioned and the Pod is single-tenant and ephemeral, so the
        // shared-machine threat that check guards against doesn't apply here —
        // mark it trusted for the whole container via git's env-based config
        // (no gitconfig file, no HOME dependency). `*` covers nested paths like
        // submodules, which each get their own ownership check.
        for (k, v) in [
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "safe.directory"),
            ("GIT_CONFIG_VALUE_0", "*"),
        ] {
            env.push(EnvVar {
                name: k.to_string(),
                value: Some(v.to_string()),
                value_from: None,
            });
        }
    }

    let mut step_mounts: Vec<VolumeMount> = Vec::new();
    if let Some(m) = results_mount.clone() {
        step_mounts.push(m);
    }
    if let Some(m) = workspace_mount.clone() {
        step_mounts.push(m);
    }
    if let Some(m) = artifacts_mount.clone() {
        step_mounts.push(m);
    }

    // A forge credential (ADR-0076 §9): ONLY as files on a read-only tmpfs
    // Secret volume on the Step container — never env, a URL or argv. The
    // image and command are the Step's own; Run creation decided this Step
    // may hold the credential.
    //
    // The Step's own secrets (ADR-0014) are files in the same directory,
    // from the per-Pod `<pod>-secrets` Secret: one file per secret, and an
    // env var only for an `env: true` secret, read from that Secret by the
    // kubelet (`secretKeyRef`). No value is ever in the Pod spec.
    let has_forge_credential = spec
        .forge_token
        .as_ref()
        .is_some_and(|f| f.credential.is_some());
    let has_step_secrets = !spec.resolved_secrets.is_empty();
    let mut forge_token_volume: Option<Volume> = None;
    if has_forge_credential && !has_step_secrets {
        step_mounts.push(VolumeMount {
            name: FORGE_SECRETS_VOLUME.to_string(),
            mount_path: FORGE_SECRETS_MOUNT_PATH.to_string(),
            read_only: Some(true),
            ..Default::default()
        });
        forge_token_volume = Some(Volume {
            name: FORGE_SECRETS_VOLUME.to_string(),
            secret: Some(k8s_openapi::api::core::v1::SecretVolumeSource {
                secret_name: Some(forge_token_secret_name(name)),
                ..Default::default()
            }),
            ..Default::default()
        });
    } else if has_step_secrets {
        step_mounts.push(VolumeMount {
            name: STEP_SECRETS_VOLUME.to_string(),
            mount_path: FORGE_SECRETS_MOUNT_PATH.to_string(),
            read_only: Some(true),
            ..Default::default()
        });
        forge_token_volume = Some(step_secrets_volume(name, has_forge_credential));
        for (key, _) in spec.resolved_secrets.iter() {
            if spec.secrets.iter().any(|s| s.env && &s.name == key) {
                env.push(step_secret_env(name, key));
            }
        }
    }
    if forge_token_volume.is_some() {
        env.push(EnvVar {
            name: SECRETS_DIR_ENV.to_string(),
            value: Some(FORGE_SECRETS_MOUNT_PATH.to_string()),
            value_from: None,
        });
    }
    let (image, command) = (spec.image.clone(), spec.command.clone());

    // A `registry_auth` Step (ADR-0018, amendment of 2026-11-12): the
    // credential resolved at launch, as a tmpfs file, with `DOCKER_CONFIG`
    // pointing at its directory. Never env.
    let mut registry_volume: Option<Volume> = None;
    if step_registry_dockerconfig(spec).is_some() {
        env.push(EnvVar {
            name: "DOCKER_CONFIG".into(),
            value: Some(REGISTRY_AUTH_MOUNT_PATH.to_string()),
            value_from: None,
        });
        step_mounts.push(VolumeMount {
            name: REGISTRY_AUTH_VOLUME.to_string(),
            mount_path: REGISTRY_AUTH_MOUNT_PATH.to_string(),
            read_only: Some(true),
            ..Default::default()
        });
        registry_volume = Some(Volume {
            name: REGISTRY_AUTH_VOLUME.to_string(),
            secret: Some(k8s_openapi::api::core::v1::SecretVolumeSource {
                secret_name: Some(registry_secret_name(name)),
                ..Default::default()
            }),
            ..Default::default()
        });
    }

    // Per-attempt OIDC token (ADR-0015): tmpfs Secret mount + a pointer env
    // var. The token itself NEVER rides in env or argv.
    let mut oidc_volume: Option<Volume> = None;
    if spec.oidc_token.is_some() {
        env.push(EnvVar {
            name: "SCARAB_OIDC_TOKEN_FILE".to_string(),
            value: Some(format!("{OIDC_TOKEN_MOUNT_PATH}/{OIDC_TOKEN_KEY}")),
            value_from: None,
        });
        step_mounts.push(VolumeMount {
            name: OIDC_TOKEN_VOLUME.to_string(),
            mount_path: OIDC_TOKEN_MOUNT_PATH.to_string(),
            read_only: Some(true),
            ..Default::default()
        });
        oidc_volume = Some(Volume {
            name: OIDC_TOKEN_VOLUME.to_string(),
            secret: Some(k8s_openapi::api::core::v1::SecretVolumeSource {
                secret_name: Some(oidc_secret_name(name)),
                ..Default::default()
            }),
            ..Default::default()
        });
    }

    let container = Container {
        name: STEP_CONTAINER.to_string(),
        image: Some(image),
        command: (!command.is_empty()).then_some(command),
        env: Some(env),
        // A `rootless-buildkit` sandbox (ADR-0018, amendment of 2026-11-12).
        security_context: Some(if spec.sandbox.is_some() {
            sandbox_security_context()
        } else {
            step_security_context(spec)
        }),
        volume_mounts: (!step_mounts.is_empty()).then_some(step_mounts),
        // Steps run in the workspace (ADR-0008 convention).
        working_dir: workspace.then(|| WORKSPACE_MOUNT_PATH.to_string()),
        ..Default::default()
    };

    let mut labels = std::collections::BTreeMap::from([
        (
            "app.kubernetes.io/managed-by".to_string(),
            "scarab".to_string(),
        ),
        ("scarab.io/run".to_string(), sanitize_label(&step.run.0)),
        ("scarab.io/step".to_string(), sanitize_label(&step.step.0)),
        ("scarab.io/attempt".to_string(), sanitize_label(&attempt)),
        (VALUE_LEDGER_LABEL.to_string(), "1".to_string()),
    ]);
    // Shared-service opt-in (ADR-0058): one label per `uses:` name so each named
    // service's NetworkPolicy admits this Pod (least-privilege — a Pod that opts
    // into nothing carries no service label and every service NetworkPolicy
    // denies it). The label key is the service-name-scoped selector the matching
    // `build_network_policy` ingress rule looks for.
    for name in &spec.uses {
        labels.insert(service_uses_label(name), "true".to_string());
    }

    // Egress wiring (ADR-0042): a shared emptyDir + the sidecar as a native
    // sidecar (initContainer with restartPolicy Always), so it starts alongside
    // the step and the kubelet terminates it after the step exits — its window to
    // drain results — without blocking the Pod's terminal phase.
    let mut volumes: Vec<Volume> = Vec::new();
    let mut init_containers: Vec<Container> = Vec::new();
    if let Some(e) = egress {
        volumes.push(Volume {
            name: RESULTS_VOLUME.to_string(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        init_containers.push(egress_sidecar(
            step,
            &attempt,
            results_mount.as_ref().unwrap(),
            e,
        ));
    }
    if let Some(v) = forge_token_volume {
        volumes.push(v);
    }
    if let Some(v) = registry_volume {
        volumes.push(v);
    }
    if let Some(v) = oidc_volume {
        volumes.push(v);
    }
    let mut annotations = std::collections::BTreeMap::new();
    if spec.sandbox.is_some() {
        // AppArmor unconfined for rootless buildkit (user-namespace worker).
        annotations.insert(
            format!("container.apparmor.security.beta.kubernetes.io/{STEP_CONTAINER}"),
            "unconfined".to_string(),
        );
    }
    if workspace {
        volumes.push(Volume {
            name: WORKSPACE_VOLUME.to_string(),
            // ADR-0061 s3-feed: DELETE ME with the driver (git-bug 0628369).
            // ↑ THE one line that chooses the volume kind, and the one line s2b
            // replaces with a `CSIVolumeSource` for `workspace.scarab.io`. An
            // `emptyDir` means the whole snapshot is copied onto this node before
            // the Step starts (eager); the driver mounts it as a read-only lower
            // layer with a pod-local writable upper layer and transfers only what
            // the Step actually reads (lazy). Everything else in this slice is
            // preparation for changing this expression.
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        volumes.push(Volume {
            name: CTL_VOLUME.to_string(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        // The input snapshot roots ride on the Pod as EVIDENCE — what this Pod was
        // fed, readable by anyone with `get pod`, durable across a control-plane
        // restart. Written only when there ARE inputs (git-bug 7f05f39): an
        // always-present-but-sometimes-empty annotation made "is this a workspace
        // Pod" and "does it need a feed" the same key with two meanings.
        // Deliberately NOT control flow any more — the fetcher gets its roots from
        // its own container env, which is the more durable of the two.
        if !spec.workspace_inputs.is_empty() {
            annotations.insert(
                ANNOTATION_WS_INPUTS.to_string(),
                spec.workspace_inputs.join(","),
            );
        }
        // Authored per-path publishing (ADR-0007) rides the Pod too, for the same
        // reason: the egress prune must be identical after a control-plane restart.
        if !spec.workspace_outputs.is_empty() {
            annotations.insert(
                ANNOTATION_WS_OUTPUTS.to_string(),
                spec.workspace_outputs.join(","),
            );
        }
        // The cache context (ADR-0065 s1) rides the Pod for the same reason:
        // the drain's --cache-dirs and the settle-side upsert's key must be
        // identical after a control-plane restart. Written only when the key
        // RESOLVED — a disabled cache (key: None) leaves no trace, so neither
        // the drain exclusion nor the upsert ever fires for it.
        if let Some(cache) = &spec.cache {
            if let Some(key) = &cache.key {
                if !cache.dirs.is_empty() {
                    annotations.insert(ANNOTATION_CACHE_KEY.to_string(), key.clone());
                    annotations.insert(ANNOTATION_CACHE_DIRS.to_string(), cache.dirs.join(","));
                }
            }
        }
        let ws = workspace_mount.clone().unwrap();
        let ctl = ctl_mount.clone().unwrap();
        // The feed (ADR-0061 s3-feed): an init container that FETCHES the merged
        // input snapshots from the workspace service and exits. There is no marker
        // file and no `until [ -f … ]` wait loop, because there is nothing left to
        // wait for — the container does the work itself. A Step with no inputs gets
        // no init container at all, rather than a `busybox` that runs `exit 0` —
        // unless it has cache restore hints (ADR-0065 s1), which the same
        // fetcher materialises after the source (tolerantly: a 404 is a miss).
        let cache_restore: &[(String, String)] = spec
            .cache
            .as_ref()
            .map(|c| c.restore.as_slice())
            .unwrap_or(&[]);
        if !spec.workspace_inputs.is_empty() || !cache_restore.is_empty() {
            if let Some(fetch) = fetch {
                init_containers.push(workspace_fetch_container(
                    name,
                    fetch,
                    &spec.workspace_inputs,
                    cache_restore,
                    fetch.cache_restore_home_url(spec).as_deref(),
                    &ws,
                    // The same resolved number `activeDeadlineSeconds` gets
                    // below — the retry window is a fraction of THIS deadline.
                    spec.timeout_seconds.unwrap_or(default_timeout_secs),
                ));
            }
        }
        // The workspace-token Secret volume, once per Pod: the FETCHER mounts
        // it when there are inputs, and the EGRESS helper mounts it ALWAYS —
        // the drain authenticates to the Depot for every workspace step,
        // inputs or not (ADR-0061 s3-drain). Deliberately decoupled from the
        // fetch container so a step with no inputs still drains.
        if fetch.is_some() {
            volumes.push(workspace_token_volume(name));
        }
        // Native egress sidecar (ADR-0061 s3-drain): the wsfetch helper image
        // — the SAME image (and knob) as the fetcher — held open by
        // `scarab-wsfetch hold`, which ignores SIGTERM and waits for the
        // release marker exactly as the busybox `until [ -f … ]` loop did.
        // The control plane execs `scarab-wsfetch drain` in this container
        // after the step exits; the Depot URL + token file ride its env, the
        // same pair the fetch mode reads.
        let mut egress_env = vec![
            env_var(
                workspace_token::WORKSPACE_TOKEN_FILE_ENV,
                &workspace_token::workspace_token_path(),
            ),
            // The drain's whole-leg retry window is sized off the same
            // resolved step timeout the fetcher's is (ticket e140121).
            env_var(
                scarab_workspace_client::STEP_TIMEOUT_ENV,
                &spec
                    .timeout_seconds
                    .unwrap_or(default_timeout_secs)
                    .to_string(),
            ),
        ];
        // The drain's in-flight byte cap rides the SAME knob as the memory
        // limit (ticket 16a7768 item 1) — half the limit, so raising one
        // raises the other and they cannot drift apart.
        if let Some(budget) = fetch.and_then(|f| helper_transfer_budget_bytes(&f.helper_resources))
        {
            egress_env.push(env_var(
                scarab_workspace_client::TRANSFER_BYTE_BUDGET_ENV,
                &budget.to_string(),
            ));
        }
        let mut egress_mounts = match artifacts_mount.clone() {
            Some(am) => vec![ws, ctl, am],
            None => vec![ws, ctl],
        };
        // `fetch` is Some for every launchable workspace step (the launch
        // gate `workspace_feed_is_satisfiable` refuses the rest); the
        // fallback image only keeps a `debug_assert`-stripped release build
        // from panicking here.
        if let Some(fetch) = fetch {
            egress_env.push(env_var(workspace_token::WORKSPACE_URL_ENV, &fetch.url));
            // The drain sends cache-dir content to the Cache's home replica
            // (git-bug 12e2f6b) — only when the key resolved and dirs are
            // declared, the same condition the drain's --cache-dirs carries.
            if spec.cache.as_ref().is_some_and(|c| !c.dirs.is_empty()) {
                if let Some(url) = fetch.cache_save_home_url(spec) {
                    egress_env.push(env_var(workspace_token::WORKSPACE_CACHE_URL_ENV, &url));
                }
            }
            egress_mounts.push(VolumeMount {
                name: WORKSPACE_TOKEN_VOLUME.to_string(),
                mount_path: workspace_token::WORKSPACE_SECRETS_MOUNT_PATH.to_string(),
                read_only: Some(true),
                ..Default::default()
            });
        }
        init_containers.push(Container {
            name: WORKSPACE_EGRESS_CONTAINER.to_string(),
            image: Some(
                fetch
                    .map(|f| f.fetcher_image.clone())
                    .unwrap_or_else(|| DEFAULT_WSFETCH_IMAGE.to_string()),
            ),
            restart_policy: Some("Always".to_string()),
            command: Some(vec!["scarab-wsfetch".into(), "hold".into()]),
            env: Some(egress_env),
            // Operator helper resources (ticket 16a7768 item 1): with none,
            // this container was invisible to the scheduler and unbounded —
            // the drain's peak tracked workspace content, and node pressure
            // OOM-killed it into a Transient loop with nothing naming why.
            // Defaults when unset (git-bug e8b5967).
            resources: Some(helper_resource_requirements(
                &fetch
                    .map(|f| f.helper_resources.clone())
                    .unwrap_or_default(),
            )),
            // Pinned root, deliberately: root-read is the privilege the drain
            // has ALWAYS had — the busybox barrier this replaces ran as root,
            // and the control plane's `tar` read the workspace through it. A
            // 0600 file left by a `run_as_root` step must not silently vanish
            // from the snapshot because the helper image defaults to uid
            // 65532. No capabilities are dropped here for the same reason:
            // uid 0 reads other-uid files via CAP_DAC_OVERRIDE/DAC_READ_SEARCH,
            // which `drop: ALL` would remove.
            security_context: Some(SecurityContext {
                run_as_user: Some(0),
                run_as_non_root: Some(false),
                ..Default::default()
            }),
            volume_mounts: Some(egress_mounts),
            ..Default::default()
        });
    }
    if workspace {
        volumes.push(Volume {
            name: ARTIFACTS_VOLUME.to_string(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        });
        if !spec.artifacts.is_empty() {
            annotations.insert(
                ANNOTATION_ARTIFACT_GLOBS.to_string(),
                serde_json::to_string(&spec.artifacts).unwrap_or_default(),
            );
        }
    }
    // Sidecar services (ADR-0058): each declared service co-locates in THIS Pod
    // as a native sidecar (an initContainer with `restartPolicy: Always`, reusing
    // the ADR-0042 machinery), reachable by the step at `localhost:<port>`. Its
    // optional readiness probe becomes the sidecar's **startupProbe**, so the
    // kubelet holds the MAIN step container until the service is ready — the
    // durable replacement for Woodpecker's `sleep 30s`. The service image is
    // author-supplied and runs under the ADR-0039 restricted baseline, **non-root
    // by default** (its own `run_as_user`/`run_as_root` govern it — independent of
    // the step's); governed caps/privileged keyed on a *service* digest are a
    // later slice — fail-closed.
    for (i, svc) in spec.services.iter().enumerate() {
        init_containers.push(service_sidecar(i, svc));
    }

    let volumes = (!volumes.is_empty()).then_some(volumes);
    let init_containers = (!init_containers.is_empty()).then_some(init_containers);

    let mut pod = Pod {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(namespace.to_string()),
            labels: Some(labels),
            annotations: (!annotations.is_empty()).then_some(annotations),
            ..Default::default()
        },
        spec: Some(PodSpec {
            containers: vec![container],
            init_containers,
            volumes,
            restart_policy: Some("Never".to_string()),
            // The Step runs author and PR code, so it must not get the
            // namespace ServiceAccount's API token: with it mounted, anything
            // that can read a file could send the token out (git-bug b29cb9b).
            // No container Scarab adds needs it: the results sidecar
            // authenticates with its fence-scoped results token, the workspace
            // fetcher and drain with a minted token from a Secret volume, the
            // forge credential is a Secret volume too. A Step that needs the
            // API gets a ServiceAccount through a placement profile, which
            // sets `serviceAccountName` and `automountServiceAccountToken:
            // true` and is merged after this (ADR-0055).
            automount_service_account_token: Some(false),
            // Step deadline (ADR-0047): enforced by the kubelet, so a hung Pod
            // dies even if the control plane is down. The kubelet counts from
            // the Pod's start, which includes the image pull and the
            // workspace fetch, while the step's `timeout:` counts from the
            // step process starting (git-bug cfb5edb) — and one Pod deadline
            // cannot be split. So this is the outer bound, provisioning plus
            // timeout; the engine enforces each part. Exceeding it surfaces
            // as `DeadlineExceeded` → `Timeout`, or never-started infra when
            // the step container never ran.
            active_deadline_seconds: Some(i64::from(pod_deadline_secs(
                spec.timeout_seconds.unwrap_or(default_timeout_secs),
            ))),
            // Pod-level fsGroup + supplementalGroups.
            //
            // INVARIANT (git-bug 908f534): /workspace ownership is the STEP's
            // contract — a workspace Pod's `fsGroup` is ALWAYS `WORKSPACE_GID`;
            // services get group *membership* (`supplementalGroups`), never
            // *ownership* (`fsGroup`).
            //
            // `fsGroup` is what the kubelet chowns the Pod's volumes to at mount
            // time. The fetcher (uid 65532) materializes the snapshot into the
            // `/workspace` emptyDir and widens it for the workspace group; if a
            // uid-pinning sidecar service (ADR-0058) were allowed to displace
            // `fsGroup` instead, the kubelet would hand `/workspace` to the
            // service's gid and the step would be refused its own workspace
            // before it starts. The displacement bought the service nothing: a
            // sidecar mounts NO volumes in this Pod (its scratch — e.g. postgres
            // PGDATA — is its image's own writable layer, which fsGroup never
            // touches), so its pinned gid is delivered as a supplementalGroup —
            // and `fsGroup` is itself in every container's supplementary groups,
            // so the service keeps group access to anything chowned here.
            //
            // `supplementalGroups` is what decides whether the STEP can write the
            // CAS-restored `/workspace`, which is owned by `WORKSPACE_GID` and made
            // group-writable at feed time. Under the ADR-0039 baseline all caps
            // (incl. `DAC_OVERRIDE`) are dropped, so a step — even an admitted
            // `run_as_root` one at uid 0 — only gets there via group membership.
            // Grant it explicitly on every workspace Pod instead of relying on
            // fsGroup (git-bug b04697f). Costs no capability, changes no ownership.
            security_context: {
                let fs_group = workspace.then_some(WORKSPACE_GID);
                let mut supplemental_groups: Vec<i64> =
                    workspace.then(|| vec![WORKSPACE_GID]).unwrap_or_default();
                for gid in spec.services.iter().filter_map(service_pinned_gid) {
                    if !supplemental_groups.contains(&gid) {
                        supplemental_groups.push(gid);
                    }
                }
                (fs_group.is_some() || !supplemental_groups.is_empty()).then(|| {
                    k8s_openapi::api::core::v1::PodSecurityContext {
                        fs_group,
                        supplemental_groups: (!supplemental_groups.is_empty())
                            .then_some(supplemental_groups),
                        ..Default::default()
                    }
                })
            },
            termination_grace_period_seconds: workspace.then_some(WORKSPACE_TERMINATION_GRACE_SECS),
            ..Default::default()
        }),
        ..Default::default()
    };
    pass_through_k8s_expansion(&mut pod);
    pod
}

/// Apply the operator placement config + the step's requested placement to a
/// freshly built Pod (ADR-0055). Layer order (later wins): **baseline** → each
/// named **PlacementProfile** (in listed order) → the governed **`k8s_overlay`**.
/// Container resources are applied to the step container from the step's
/// `resources`, falling back per-field to the baseline default. Each layer is
/// strategic-merged onto the Pod in turn (see [`strategic_merge`]): objects merge,
/// the Pod's keyed lists (containers, env, volumes, …) merge item by item,
/// tolerations accumulate, and every other list replaces.
///
/// Returns `Err` if a step names a PlacementProfile absent from the registry; if
/// a step names a `registry_auth_only` profile without asking for
/// `registry_auth` (see [`registry_auth_only_applies`], checked before the
/// profile is merged); or if a layer names or removes a container Scarab added
/// to the Pod other than the step container (the results-egress sidecar, the
/// workspace containers, service sidecars): those carry Scarab's own wiring.
/// The step author's `k8s_overlay` is held to more: it may set only the fields
/// in [`AUTHOR_OVERLAY_FIELDS`] and the label, annotation and toleration keys
/// `placement.author_overlay` lists ([`author_overlay_refusals`], the same
/// check the server makes at Run creation), it may not name a volume the Pod
/// already holds, and it may add to the Pod but not change or remove anything
/// Scarab, the baseline or a profile set. The operator's layers are not
/// limited by these rules. An error the overlay causes is marked
/// [`PlacementError::authored`].
/// Fail-closed, never a silently mis-scheduled or mis-wired Pod. A no-op
/// (returns the Pod unchanged) when there is no baseline, no profile, no overlay
/// and no resources, preserving the pre-0055 behavior exactly. `step` names the
/// Step in an error.
fn apply_placement(
    mut pod: Pod,
    step: &str,
    spec: &StepSpec,
    placement: &PlacementConfig,
) -> Result<Pod, PlacementError> {
    // 1. Container resources (typed) onto the step container, baseline-defaulted.
    if let Some(resources) = step_container_resources(&spec.resources, &placement.default_resources)
    {
        if let Some(pod_spec) = pod.spec.as_mut() {
            if let Some(c) = pod_spec
                .containers
                .iter_mut()
                .find(|c| c.name == STEP_CONTAINER)
            {
                c.resources = Some(resources);
            }
        }
    }

    // 2. The layers, in order: baseline → named profiles (in order) → k8s_overlay.
    // The bool marks the step author's overlay, which is held to
    // `AUTHOR_OVERLAY_FIELDS` and may not change what the layers before it set.
    let mut layers: Vec<(String, &serde_json::Value, bool)> = Vec::new();
    if let Some(base) = &placement.baseline {
        layers.push(("the placement baseline".to_string(), base, false));
    }
    for name in &spec.placement_profiles {
        // Not the author's fault once Run creation checked the name: the
        // operator removed the profile after the Run was created, or two
        // replicas hold different config during a roll, which a retry covers.
        let profile = placement
            .profile(name)
            .ok_or_else(|| placement.unknown_profile(step, name))?;
        // The Step as the Pipeline file wrote it: no retry changes it.
        if profile.registry_auth_only
            && !registry_auth_only_applies(step, name, spec).map_err(PlacementError::authored)?
        {
            continue;
        }
        if let Some(k8s) = &profile.k8s {
            layers.push((format!("placement_profile `{name}`"), k8s, false));
        }
    }
    if let Some(o) = &spec.k8s_overlay {
        layers.push(("the step's k8s_overlay".to_string(), o, true));
    }
    layers.retain(|(_, layer, _)| !layer.is_null());
    if layers.is_empty() {
        return Ok(pod);
    }

    // 3. Merge each layer onto the Pod in turn. k8s_openapi serializes with the
    // k8s JSON field names (nodeSelector, tolerations…), which is exactly what an
    // operator writes into a baseline/profile/overlay. Applying the layers one at
    // a time (rather than merging them into one overlay first) lets every check
    // name the layer that tripped it.
    let mut pod_value = serde_json::to_value(&pod).map_err(|e| format!("pod encode: {e}"))?;
    let built = ScarabOwned::of(&pod_value);
    for (source, layer, authored) in &layers {
        pod = merge_layer(
            &mut pod_value,
            &built,
            source,
            layer,
            authored.then_some(&placement.author_overlay),
        )
        .map_err(|message| PlacementError {
            authored: *authored,
            message,
        })?;
    }
    Ok(pod)
}

/// Why [`apply_placement`] did not build the step Pod.
#[derive(Debug)]
struct PlacementError {
    /// The Step as its author wrote it was refused: its `k8s_overlay` (a
    /// field it may not set, a change to what the layers before it set, or a
    /// Pod that does not decode once it is merged), or a
    /// `registry_auth_only` profile named on a Step that may not have it.
    /// The step fails with the reason. Otherwise the operator's config or
    /// Scarab's wiring is at fault (an unknown profile, a profile that
    /// changes Scarab's containers).
    authored: bool,
    message: String,
}

impl From<String> for PlacementError {
    fn from(message: String) -> Self {
        PlacementError {
            authored: false,
            message,
        }
    }
}

impl std::fmt::Display for PlacementError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl PlacementError {
    /// A refusal of the Step as its author wrote it.
    fn authored(message: String) -> Self {
        PlacementError {
            authored: true,
            message,
        }
    }

    /// The launch's error: [`ExecError::Refused`] for the author's overlay,
    /// which the scheduler records as the step's `Config` failure with this
    /// reason, [`ExecError::Launch`] for the rest.
    fn into_exec_error(self) -> ExecError {
        if self.authored {
            ExecError::Refused(self.message)
        } else {
            ExecError::Launch(self.message)
        }
    }
}

/// Merge one placement layer onto `pod_value` and decode the result.
/// `author` is `Some` (the operator's lists) for the step author's
/// `k8s_overlay`, which is held to [`AUTHOR_OVERLAY_FIELDS`] and may not
/// change what the layers before it set.
fn merge_layer(
    pod_value: &mut serde_json::Value,
    built: &ScarabOwned,
    source: &str,
    layer: &serde_json::Value,
    author: Option<&AuthorOverlayConfig>,
) -> Result<Pod, String> {
    refuse_patch_directives(source, layer)?;
    built.refuse_named_in(source, layer)?;
    // The author's overlay: only the allowed fields, no volume name the Pod
    // already holds, and nothing Scarab, the baseline or a profile set may
    // change (the Pod as it stands before the overlay is merged).
    let before = match author {
        Some(allowed) => {
            let refused = author_overlay_refusals(layer, allowed);
            if !refused.is_empty() {
                return Err(refused.join("; "));
            }
            author_overlay::refuse_existing_volumes(pod_value, layer)?;
            Some(pod_value.clone())
        }
        None => None,
    };
    strategic_merge(pod_value, layer, MergeAt::Pod);
    built.check_kept(source, pod_value)?;
    if let Some(before) = &before {
        author_overlay::refuse_changes(before, pod_value)?;
    }
    // Decode after every layer, so a layer that leaves an invalid Pod is the
    // one the error names.
    serde_json::from_value(pod_value.clone())
        .map_err(|e| format!("{source} leaves a Pod that does not decode: {e}"))
}

/// What the ResourceQuota admission plugin writes into its denial, as the
/// API server prefixes it: `pods "x" is forbidden: exceeded quota: <name>,
/// requested: ...`. A message that only holds the words "exceeded quota"
/// (a policy's or a webhook's own text) is not this shape.
const RESOURCE_QUOTA_DENIAL: &str = "is forbidden: exceeded quota: ";

/// Whether a `pods.create` answered with `code` and `message` may be the
/// step's `k8s_overlay`'s fault, so the launch asks the API server again
/// with dry runs. A 400 or 422 is an object the API server will not accept.
/// A 403 is an admission denial (Pod Security, a LimitRange, an admission
/// policy or webhook) or an RBAC denial; the dry runs tell them apart,
/// because an RBAC denial fails the dry run without the overlay too
/// (git-bug 54b98bf). A ResourceQuota denial is not: the plugin evaluates
/// dry runs too, so the same Pod is denied again and the Pod without the
/// overlay (asking for less) passes, yet the same Pod is admitted once
/// other Pods finish. It stays a launch error the scheduler retries.
fn overlay_may_be_refused(code: u16, message: &str) -> bool {
    match code {
        400 | 422 => true,
        403 => !message.contains(RESOURCE_QUOTA_DENIAL),
        _ => false,
    }
}

/// What a dry-run create of a Pod answered.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DryRun {
    /// The API server would admit the Pod.
    Passes,
    /// The API server refused it with a `Status` of `code` and `message`.
    Denied { code: u16, message: String },
    /// Anything else: a transport error, an answer that is not a `Status`.
    Failed,
}

/// A dry-run create (`?dryRun=All`) of `pod`: the API server runs
/// validation and admission (webhooks, policies, quota) and stores nothing.
async fn dry_run_create(pods: &Api<Pod>, pod: &Pod) -> DryRun {
    let dry_run = PostParams {
        dry_run: true,
        ..Default::default()
    };
    match pods.create(&dry_run, pod).await {
        Ok(_) => DryRun::Passes,
        Err(kube::Error::Api(ae)) => DryRun::Denied {
            code: ae.code,
            message: ae.message,
        },
        Err(e) => {
            tracing::info!(error = %e, "a dry-run create of a step Pod failed");
            DryRun::Failed
        }
    }
}

/// The most bytes of an API server message a step failure carries. The
/// message reaches the Run's author; a webhook's text can be long.
const ADMISSION_MESSAGE_MAX_BYTES: usize = 1024;

/// What a cut message ends with, so a reader sees it was cut.
const ADMISSION_MESSAGE_CUT: &str = "…";

/// `message` cut to [`ADMISSION_MESSAGE_MAX_BYTES`] on a char boundary,
/// with [`ADMISSION_MESSAGE_CUT`] after a cut. A cut can fall inside a
/// secret value the message quotes; the server redacts a failure cause up
/// to its end, so the value's first bytes there are `***` too.
fn capped_admission_message(message: &str) -> std::borrow::Cow<'_, str> {
    if message.len() <= ADMISSION_MESSAGE_MAX_BYTES {
        return message.into();
    }
    let mut end = ADMISSION_MESSAGE_MAX_BYTES;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ADMISSION_MESSAGE_CUT}", &message[..end]).into()
}

/// The name every step Pod admission policy the chart renders starts with
/// (deploy/helm/scarab/templates/admission-policy.yaml), as the API server
/// quotes it in a denial: `ValidatingAdmissionPolicy '<name>' with binding
/// '<name>' denied request: <message>`.
const STEP_POD_POLICY_DENIAL: &str = "ValidatingAdmissionPolicy 'scarab-step-pods.";

/// The step's failure when `pods.create` was denied by the chart's step Pod
/// admission policy (git-bug 07f0de3), or `None` for any other error. The
/// policy refuses a Pod that names another Secret or ServiceAccount, or a
/// host namespace or path; that does not pass on a retry, so the step fails
/// with the API server's reason instead of a launch error the scheduler
/// retries until the Run dead-letters. A denial is a 403 (the policy's
/// `reason: Forbidden`) or a 422 (a validation with no reason, or one that
/// could not be evaluated under `failurePolicy: Fail`).
fn admission_policy_refusal(e: &kube::Error) -> Option<ExecError> {
    match e {
        kube::Error::Api(ae)
            if matches!(ae.code, 403 | 422) && ae.message.contains(STEP_POD_POLICY_DENIAL) =>
        {
            Some(ExecError::Refused(format!(
                "the cluster's step Pod admission policy refused the step Pod: {}",
                capped_admission_message(&ae.message)
            )))
        }
        _ => None,
    }
}

/// The step's failure when `pods.create` answered `code` with `message`
/// for a step with a `k8s_overlay`, or `None` to keep the launch error.
/// `with_overlay` is what a dry-run create of the same Pod answered after
/// that, and `passes_without_overlay` whether the Pod without the overlay
/// passed a dry-run create (`None`: not asked). The fault is the overlay's
/// only when the same Pod is denied again in a way that may be the
/// overlay's (a denial gone by the dry run was of the moment) and the Pod
/// without the overlay passes. The failure carries the dry run's message.
fn overlay_refusal(
    code: u16,
    message: &str,
    with_overlay: Option<&DryRun>,
    passes_without_overlay: Option<bool>,
) -> Option<ExecError> {
    if !overlay_may_be_refused(code, message) || passes_without_overlay != Some(true) {
        return None;
    }
    match with_overlay {
        Some(DryRun::Denied { code, message }) if overlay_may_be_refused(*code, message) => {
            Some(ExecError::Refused(format!(
                "the step's k8s_overlay makes a Pod Kubernetes refuses: {}",
                capped_admission_message(message)
            )))
        }
        _ => None,
    }
}

/// Whether a `registry_auth_only` profile (one that carries a registry
/// credential, such as a ServiceAccount with a push role) applies to `spec`.
/// An author names profiles, so the operator's marker is what keeps such a
/// profile off a Step that runs repository code:
///
/// - a Step without `registry_auth` (a run Step, the build library's
///   sandboxed build Step) may not name it: `Err`, which fails the Step
///   (Run creation refuses the Run first, [`PlacementConfig::profile_refusals`]);
/// - a `registry_auth` Step the launch did not find eligible for a
///   credential (a fork pull request, a Run locked out of its Environment, a
///   Step from the Pipeline file or an untrusted library) runs without it:
///   `Ok(false)`, so a fork's push Step still succeeds and pushes nothing;
/// - a `registry_auth` Step the launch found eligible for a credential gets
///   it, whether or not a credential resolved: `Ok(true)`.
fn registry_auth_only_applies(step: &str, name: &str, spec: &StepSpec) -> Result<bool, String> {
    match &spec.registry_auth {
        None => Err(registry_auth_only_refusal(step, name)),
        Some(auth) if !auth.credential_eligible => {
            tracing::info!(
                %step,
                profile = %name,
                "placement profile left out: it carries a registry credential, and this launch \
                 did not find the step eligible for one (a fork pull request, a locked-out Run, \
                 or a step its library's trust does not cover)"
            );
            Ok(false)
        }
        // A sidecar service would run under the profile's ServiceAccount as
        // `service-N`, which an IRSA skip list does not name (git-bug
        // d2a8efc). The compiler refuses `services:` beside `registry_auth`;
        // this covers a spec that reached the executor another way.
        Some(_) if !spec.services.is_empty() => Err(format!(
            "placement profile `{name}` carries a registry credential; step `{step}` has \
             sidecar `services`, which would run with it"
        )),
        Some(_) => Ok(true),
    }
}

/// The refusal for a `registry_auth_only` profile named on a Step without
/// `registry_auth`, at Run creation and at launch.
fn registry_auth_only_refusal(step: &str, name: &str) -> String {
    format!(
        "placement profile `{name}` carries a registry credential and applies only to a step \
         with `registry_auth`; step `{step}` has none. Name it only for the step that pushes \
         (for an invoke, `placement_profiles: {{ push: [{name}] }}`)"
    )
}

/// Refuse a layer that holds a key starting with `$` anywhere: Kubernetes'
/// strategic-merge directives (`$patch`, `$retainKeys`, `$deleteFromPrimitiveList`,
/// …). [`strategic_merge`] does not support them, and merging one as a plain
/// field would do something other than what its author meant.
fn refuse_patch_directives(source: &str, layer: &serde_json::Value) -> Result<(), String> {
    match layer {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                if key.starts_with('$') {
                    return Err(format!(
                        "{source} uses the patch directive `{key}`; Scarab's strategic merge \
                         does not support `$` directives"
                    ));
                }
                refuse_patch_directives(source, value)?;
            }
            Ok(())
        }
        serde_json::Value::Array(items) => items
            .iter()
            .try_for_each(|item| refuse_patch_directives(source, item)),
        _ => Ok(()),
    }
}

/// What [`build_pod`] put in a step Pod that a placement layer may not change,
/// taken from the Pod's JSON before any layer is merged: the containers Scarab
/// added beside the step container, every volume, and the step container's
/// env and mounts. They carry Scarab's own wiring (the results sidecar and its
/// fence token, the workspace fetch and drain, the forge, registry, OIDC and
/// secret mounts, and the `{run, step, attempt}` fence the drain reads off the
/// step's env). A layer may merge onto the step container and add containers,
/// volumes, env and mounts under new names and paths.
struct ScarabOwned {
    /// Every container in the built Pod, as (`spec` list field, name); the step
    /// container is among them, so removing it is caught too.
    containers: Vec<(&'static str, String)>,
    /// The built Pod's `spec.volumes` items, as built.
    volumes: Vec<serde_json::Value>,
    /// The step container's `env` items, as built.
    step_env: Vec<serde_json::Value>,
    /// The step container's `volumeMounts` items, as built.
    step_mounts: Vec<serde_json::Value>,
    /// The step container's `volumeDevices` items, as built.
    step_devices: Vec<serde_json::Value>,
}

impl ScarabOwned {
    fn of(pod: &serde_json::Value) -> Self {
        let containers = ["containers", "initContainers"]
            .into_iter()
            .flat_map(|field| {
                json_items(pod, &format!("/spec/{field}"))
                    .iter()
                    .filter_map(|c| json_str(c, "name"))
                    .map(move |name| (field, name.to_string()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let step = step_container_json(pod);
        let step_items = |pointer: &str| {
            step.map(|c| json_items(c, pointer).to_vec())
                .unwrap_or_default()
        };
        ScarabOwned {
            containers,
            volumes: json_items(pod, "/spec/volumes").to_vec(),
            step_env: step_items("/env"),
            step_mounts: step_items("/volumeMounts"),
            step_devices: step_items("/volumeDevices"),
        }
    }

    fn is_scarab_volume(&self, name: &str) -> bool {
        self.volumes
            .iter()
            .any(|v| json_str(v, "name") == Some(name))
    }

    /// Refuse a layer that names, before it is merged, something Scarab owns: a
    /// container other than the step container (in `containers` or
    /// `initContainers`), a volume in `spec.volumes`, or an env variable or a
    /// mount path Scarab set on the step container. A strategic merge would
    /// merge the layer's fields into it.
    fn refuse_named_in(&self, source: &str, layer: &serde_json::Value) -> Result<(), String> {
        for field in ["containers", "initContainers"] {
            for name in json_items(layer, &format!("/spec/{field}"))
                .iter()
                .filter_map(|c| json_str(c, "name"))
            {
                // The step container is open to change, but only as itself:
                // an init container named `step` is not it.
                if field == "containers" && name == STEP_CONTAINER {
                    continue;
                }
                if is_scarab_container_name(name) || self.containers.iter().any(|(_, n)| n == name)
                {
                    return Err(format!(
                        "{source} names container `{name}` in `spec.{field}`; Scarab adds that \
                         container to the step Pod, so a placement layer may not change it. \
                         Only the `{STEP_CONTAINER}` container can be changed, and an added \
                         container needs a name of its own"
                    ));
                }
            }
        }
        for name in json_items(layer, "/spec/volumes")
            .iter()
            .filter_map(|v| json_str(v, "name"))
        {
            if self.is_scarab_volume(name) {
                return Err(format!(
                    "{source} names volume `{name}` in `spec.volumes`; Scarab created that \
                     volume for the step Pod, so a placement layer may not change it. An \
                     added volume needs a name of its own"
                ));
            }
        }
        // Every `step` entry in the layer, not only the first: a strategic
        // merge applies each of them in turn.
        for step in json_items(layer, "/spec/containers")
            .iter()
            .filter(|c| json_str(c, "name") == Some(STEP_CONTAINER))
        {
            for name in json_items(step, "/env")
                .iter()
                .filter_map(|e| json_str(e, "name"))
            {
                if self
                    .step_env
                    .iter()
                    .any(|e| json_str(e, "name") == Some(name))
                {
                    return Err(format!(
                        "{source} sets env `{name}` on the `{STEP_CONTAINER}` container; \
                         Scarab or the step set it, so a placement layer may not change it. \
                         An added variable needs a name of its own"
                    ));
                }
            }
            for path in json_items(step, "/volumeMounts")
                .iter()
                .filter_map(|m| json_str(m, "mountPath"))
            {
                let wanted = normalize_mount_path(path);
                if let Some(ours) = self.step_mounts.iter().find(|m| {
                    json_str(m, "mountPath").map(normalize_mount_path) == Some(wanted.clone())
                }) {
                    let volume = json_str(ours, "name").unwrap_or_default();
                    return Err(format!(
                        "{source} sets a volumeMount at `{path}` on the `{STEP_CONTAINER}` \
                         container; Scarab mounts volume `{volume}` there, so a placement \
                         layer may not change it. An added mount needs a path of its own"
                    ));
                }
            }
        }
        Ok(())
    }

    /// After a layer is merged, check that everything Scarab owns is still in
    /// the Pod as built, and that no container reaches a Scarab volume it was
    /// not built with. This catches what [`Self::refuse_named_in`] cannot see,
    /// such as `volumes: null`, `env: null` or `initContainers: null`.
    fn check_kept(&self, source: &str, pod: &serde_json::Value) -> Result<(), String> {
        for (field, name) in &self.containers {
            let kept = json_items(pod, &format!("/spec/{field}"))
                .iter()
                .any(|c| json_str(c, "name") == Some(name));
            if !kept {
                return Err(format!(
                    "{source} removes container `{name}` from `spec.{field}`; Scarab adds \
                     that container to the step Pod, and a placement layer may not remove it"
                ));
            }
        }
        let volumes = json_items(pod, "/spec/volumes");
        if let Some(volume) = self.volumes.iter().find(|v| !volumes.contains(v)) {
            let name = json_str(volume, "name").unwrap_or_default();
            return Err(format!(
                "{source} removes or changes volume `{name}`; Scarab created that volume \
                 for the step Pod, and a placement layer may not change it"
            ));
        }
        let step = step_container_json(pod);
        let step_items = |pointer: &str| step.map(|c| json_items(c, pointer)).unwrap_or_default();
        let env = step_items("/env");
        if let Some(var) = self.step_env.iter().find(|e| !env.contains(e)) {
            let name = json_str(var, "name").unwrap_or_default();
            return Err(format!(
                "{source} removes or changes env `{name}` on the `{STEP_CONTAINER}` \
                 container; Scarab or the step set it, and a placement layer may not change it"
            ));
        }
        // The step's mounts and devices of Scarab's volumes are exactly the
        // built ones: none removed or changed, and none added at a new path.
        for (field, ours) in [
            ("volumeMounts", &self.step_mounts),
            ("volumeDevices", &self.step_devices),
        ] {
            let now: Vec<&serde_json::Value> = step_items(&format!("/{field}"))
                .iter()
                .filter(|m| json_str(m, "name").is_some_and(|n| self.is_scarab_volume(n)))
                .collect();
            let same = now.len() == ours.len() && ours.iter().all(|m| now.contains(&m));
            if !same {
                return Err(format!(
                    "{source} changes the `{STEP_CONTAINER}` container's `{field}` of \
                     Scarab's volumes; Scarab set them, and a placement layer may not \
                     remove, change or add one"
                ));
            }
        }
        // A container a layer added may not use a Scarab volume at all.
        for field in ["containers", "initContainers", "ephemeralContainers"] {
            for container in json_items(pod, &format!("/spec/{field}")) {
                let name = json_str(container, "name").unwrap_or_default();
                if self
                    .containers
                    .iter()
                    .any(|(f, n)| *f == field && n == name)
                {
                    continue;
                }
                let reached = ["/volumeMounts", "/volumeDevices"]
                    .iter()
                    .flat_map(|p| json_items(container, p))
                    .filter_map(|m| json_str(m, "name"))
                    .find(|v| self.is_scarab_volume(v));
                if let Some(volume) = reached {
                    return Err(format!(
                        "{source} adds container `{name}` in `spec.{field}` that mounts volume \
                         `{volume}`; Scarab created that volume for its own containers, and \
                         a container a placement layer adds may not use it"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// A mount path with empty and `.` segments removed and no trailing `/`, so
/// `/workspace/`, `//workspace` and `/./workspace` compare equal to
/// `/workspace`.
fn normalize_mount_path(path: &str) -> String {
    let segments: Vec<&str> = path
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    let joined = segments.join("/");
    if path.starts_with('/') {
        format!("/{joined}")
    } else {
        joined
    }
}

/// The array at `pointer` in `value`, or an empty slice when it is absent or not
/// an array.
fn json_items<'a>(value: &'a serde_json::Value, pointer: &str) -> &'a [serde_json::Value] {
    value
        .pointer(pointer)
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// The string field `key` of a JSON object, if it is one.
fn json_str<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(serde_json::Value::as_str)
}

/// The step container's JSON in a Pod, or in a placement layer.
fn step_container_json(pod: &serde_json::Value) -> Option<&serde_json::Value> {
    json_items(pod, "/spec/containers")
        .iter()
        .find(|c| json_str(c, "name") == Some(STEP_CONTAINER))
}

/// Whether `name` is one Scarab gives a container it adds to a step Pod, whether
/// or not this Pod has it: the results-egress sidecar (ADR-0042), the workspace
/// fetcher and drain (ADR-0061), and the service sidecars (ADR-0058).
fn is_scarab_container_name(name: &str) -> bool {
    [
        RESULTS_EGRESS_CONTAINER,
        WORKSPACE_INIT_CONTAINER,
        WORKSPACE_EGRESS_CONTAINER,
    ]
    .contains(&name)
        || name
            .strip_prefix(SERVICE_CONTAINER_PREFIX)
            .is_some_and(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
}

/// Where in a Pod a [`strategic_merge`] is working; it decides how a list merges.
#[derive(Clone, Copy)]
enum MergeAt {
    /// The Pod object itself.
    Pod,
    /// The Pod's `spec`.
    PodSpec,
    /// One item of `containers`, `initContainers` or `ephemeralContainers`.
    Container,
    /// Anywhere else: every list there replaces.
    Other,
}

/// How a list field merges in [`strategic_merge`].
enum ListMerge {
    /// The patch's list replaces the base's (RFC-7386, and Kubernetes' default).
    Replace,
    /// Items are matched on these fields (Kubernetes' `patchMergeKey`): a match
    /// merges recursively at the given place, a new item is appended in order.
    ByKey(&'static [&'static str], MergeAt),
    /// The patch's items are appended, skipping exact duplicates.
    Union,
}

/// The merge rule for list `field` at `at`, following the `patchMergeKey`s
/// Kubernetes declares on the Pod fields a placement layer is likely to touch.
fn list_merge(at: MergeAt, field: &str) -> ListMerge {
    match (at, field) {
        (MergeAt::PodSpec, "containers" | "initContainers" | "ephemeralContainers") => {
            ListMerge::ByKey(&["name"], MergeAt::Container)
        }
        (MergeAt::PodSpec, "volumes" | "imagePullSecrets") => {
            ListMerge::ByKey(&["name"], MergeAt::Other)
        }
        (MergeAt::PodSpec, "hostAliases") => ListMerge::ByKey(&["ip"], MergeAt::Other),
        (MergeAt::PodSpec, "topologySpreadConstraints") => {
            ListMerge::ByKey(&["topologyKey", "whenUnsatisfiable"], MergeAt::Other)
        }
        // This differs from Kubernetes on purpose: its strategic merge replaces
        // `tolerations`. ADR-0055 §A makes the baseline's tolerations a fact
        // about the cluster that every step Pod keeps (a pool's taint), so a
        // profile that tolerates one more taint adds to them instead of
        // dropping them.
        (MergeAt::PodSpec, "tolerations") => ListMerge::Union,
        (MergeAt::Container, "env") => ListMerge::ByKey(&["name"], MergeAt::Other),
        (MergeAt::Container, "volumeMounts") => ListMerge::ByKey(&["mountPath"], MergeAt::Other),
        (MergeAt::Container, "ports") => ListMerge::ByKey(&["containerPort"], MergeAt::Other),
        (MergeAt::Container, "volumeDevices") => ListMerge::ByKey(&["devicePath"], MergeAt::Other),
        _ => ListMerge::Replace,
    }
}

/// A Kubernetes-style strategic merge of `patch` onto `base`, a Pod's JSON
/// (ADR-0055 §D). Objects merge recursively and a `null` in the patch deletes
/// the key, as in an RFC-7386 merge patch. Lists follow [`list_merge`]: the
/// Pod's keyed lists merge item by item, `tolerations` is a union, and every
/// other list (affinity terms among them) replaces, as Kubernetes does. A scalar
/// replaces. The `$patch` directives are not supported.
fn strategic_merge(base: &mut serde_json::Value, patch: &serde_json::Value, at: MergeAt) {
    use serde_json::Value;
    let Value::Object(patch) = patch else {
        *base = patch.clone();
        return;
    };
    if !base.is_object() {
        *base = Value::Object(serde_json::Map::new());
    }
    let Value::Object(base) = base else {
        return;
    };
    for (field, value) in patch {
        if value.is_null() {
            base.remove(field);
            continue;
        }
        let rule = list_merge(at, field);
        let slot = base.entry(field.clone()).or_insert(Value::Null);
        if slot.is_null() && value.is_array() && !matches!(rule, ListMerge::Replace) {
            *slot = Value::Array(Vec::new());
        }
        match (rule, slot, value) {
            (ListMerge::ByKey(keys, item_at), Value::Array(items), Value::Array(patch_items)) => {
                merge_keyed_list(items, patch_items, keys, item_at);
            }
            (ListMerge::Union, Value::Array(items), Value::Array(patch_items)) => {
                for item in patch_items {
                    if !item.is_null() && !items.contains(item) {
                        items.push(item.clone());
                    }
                }
            }
            (_, slot, value) => {
                let child = match (at, field.as_str()) {
                    (MergeAt::Pod, "spec") => MergeAt::PodSpec,
                    _ => MergeAt::Other,
                };
                strategic_merge(slot, value, child);
            }
        }
    }
}

/// Merge `patch` into the keyed list `items`: an item whose `keys` all equal an
/// existing item's merges into it; any other item is appended in order.
fn merge_keyed_list(
    items: &mut Vec<serde_json::Value>,
    patch: &[serde_json::Value],
    keys: &[&str],
    item_at: MergeAt,
) {
    for item in patch.iter().filter(|i| !i.is_null()) {
        let key: Option<Vec<&serde_json::Value>> = keys
            .iter()
            .map(|k| item.get(*k).filter(|v| !v.is_null()))
            .collect();
        let existing = key.and_then(|key| {
            items
                .iter()
                .position(|it| keys.iter().zip(&key).all(|(k, v)| it.get(*k) == Some(*v)))
        });
        match existing {
            Some(i) => strategic_merge(&mut items[i], item, item_at),
            None => {
                let mut added = serde_json::Value::Null;
                strategic_merge(&mut added, item, item_at);
                items.push(added);
            }
        }
    }
}

/// k8s `ResourceRequirements` with requests == limits (Guaranteed QoS) from
/// optional millicpu / MiB. Absent axes are simply not set.
fn resource_requirements(cpu_millis: Option<u32>, memory_mib: Option<u32>) -> ResourceRequirements {
    let mut map = std::collections::BTreeMap::new();
    if let Some(c) = cpu_millis {
        map.insert("cpu".to_string(), Quantity(format!("{c}m")));
    }
    if let Some(m) = memory_mib {
        map.insert("memory".to_string(), Quantity(format!("{m}Mi")));
    }
    ResourceRequirements {
        requests: Some(map.clone()),
        limits: Some(map),
        ..Default::default()
    }
}

/// The step container's resources: the step's own `resources`, each axis
/// falling back to the operator's `default_resources` (ADR-0055). `None` when
/// neither sets an axis, and the container then carries no resources. Used for
/// the step container of a step Pod and the shell of a debug Pod.
fn step_container_resources(
    step: &scarab_pipeline::Resources,
    defaults: &scarab_pipeline::Resources,
) -> Option<ResourceRequirements> {
    let cpu = step.cpu_millis.or(defaults.cpu_millis);
    let mem = step.memory_mib.or(defaults.memory_mib);
    (cpu.is_some() || mem.is_some()).then(|| resource_requirements(cpu, mem))
}

/// `ResourceRequirements` with a CPU request, an optional CPU limit, and a
/// memory request and limit: the three fields a require-resource-limits
/// admission policy checks (`requests.cpu`, `requests.memory`,
/// `limits.memory`) are always set. Used for every container Scarab adds to
/// a Pod (git-bug e8b5967).
fn helper_requirements(
    cpu_request_millis: u32,
    cpu_limit_millis: Option<u32>,
    memory_request_mib: u32,
    memory_limit_mib: u32,
) -> ResourceRequirements {
    let mut requests = std::collections::BTreeMap::new();
    requests.insert(
        "cpu".to_string(),
        Quantity(format!("{cpu_request_millis}m")),
    );
    requests.insert(
        "memory".to_string(),
        Quantity(format!("{memory_request_mib}Mi")),
    );
    let mut limits = std::collections::BTreeMap::new();
    if let Some(c) = cpu_limit_millis {
        limits.insert("cpu".to_string(), Quantity(format!("{c}m")));
    }
    limits.insert(
        "memory".to_string(),
        Quantity(format!("{memory_limit_mib}Mi")),
    );
    ResourceRequirements {
        requests: Some(requests),
        limits: Some(limits),
        ..Default::default()
    }
}

/// CPU request of a wsfetch helper container when the operator sets no CPU
/// (`workspace.helperCpuMillis` empty). The egress helper idles through the
/// step and works only after it; the fetcher runs before it. 50m lets the
/// scheduler count them without reserving a core per Pod. No CPU limit by
/// default: it throttles the drain's hashing, and the drain clock is already
/// the liveness bound.
const HELPER_DEFAULT_CPU_REQUEST_MILLIS: u32 = 50;
/// Memory request of a wsfetch helper container when the operator sets no
/// memory (`workspace.helperMemoryMib` empty). The holding egress helper uses
/// a few MiB; its drain peak comes after the step container has exited and
/// released its own memory, so the request stays small and the limit below
/// carries the peak.
const HELPER_DEFAULT_MEMORY_REQUEST_MIB: u32 = 64;
/// Memory limit of a wsfetch helper container when the operator sets no
/// memory. The helper holds up to the wsfetch default transfer budget
/// ([`scarab_workspace_client::DEFAULT_TRANSFER_BYTE_BUDGET`], 256 MiB) in
/// flight and reads each file whole, so its peak is about the larger of the
/// budget and the largest single workspace file. Before git-bug e8b5967 there
/// was no limit at all, and a 512 MiB default was rejected (e140121 review)
/// because it would OOM-kill a workspace holding one large file. 4 GiB keeps that
/// case working for files up to about 3.5 GiB and is not counted by the
/// scheduler; an operator who wants a tighter bound sets
/// `workspace.helperMemoryMib`. It does not derive the transfer budget: only
/// a configured value does.
const HELPER_DEFAULT_MEMORY_LIMIT_MIB: u32 = 4096;

/// Resources for the wsfetch helper containers (the fetch init container and
/// the egress hold/drain sidecar), from the operator's
/// [`WorkspaceFetch::helper_resources`]. A configured axis is applied
/// requests==limits (ticket 16a7768); an empty axis gets the defaults above,
/// so the container always has a CPU request, a memory request and a memory
/// limit (git-bug e8b5967).
fn helper_resource_requirements(res: &scarab_pipeline::Resources) -> ResourceRequirements {
    let (cpu_request, cpu_limit) = match res.cpu_millis {
        Some(c) => (c, Some(c)),
        None => (HELPER_DEFAULT_CPU_REQUEST_MILLIS, None),
    };
    let (memory_request, memory_limit) = match res.memory_mib {
        Some(m) => (m, m),
        None => (
            HELPER_DEFAULT_MEMORY_REQUEST_MIB,
            HELPER_DEFAULT_MEMORY_LIMIT_MIB,
        ),
    };
    helper_requirements(cpu_request, cpu_limit, memory_request, memory_limit)
}

/// Resources for the results-egress sidecar (ADR-0042, git-bug e8b5967). It
/// runs `sh` in a one-second sleep loop through the step, then `jq` over
/// `/scarab/results/*.json` and one `curl` POST. The server refuses results
/// over 64 KiB, so 64 MiB leaves room for `jq` and `curl` with TLS, and the
/// requests are what the idle loop uses. No CPU limit, as for the wsfetch
/// helpers. Not configurable: nothing the step does changes this
/// container's needs beyond what the server accepts.
fn results_egress_resources() -> ResourceRequirements {
    const CPU_REQUEST_MILLIS: u32 = 10;
    const MEMORY_REQUEST_MIB: u32 = 16;
    const MEMORY_LIMIT_MIB: u32 = 64;
    helper_requirements(
        CPU_REQUEST_MILLIS,
        None,
        MEMORY_REQUEST_MIB,
        MEMORY_LIMIT_MIB,
    )
}

/// The drain/fetch transfer byte budget derived from the helper's memory
/// limit: HALF the limit, leaving the other half for the scan's structures,
/// TLS buffers, and the runtime. One knob (`workspace.helperMemoryMib`) moves
/// the k8s limit and the client's cap together — see
/// [`scarab_workspace_client::TRANSFER_BYTE_BUDGET_ENV`].
fn helper_transfer_budget_bytes(res: &scarab_pipeline::Resources) -> Option<u64> {
    res.memory_mib
        .map(|mib| u64::from(mib) * 1024 * 1024 / 2)
        .map(|bytes| bytes.max(1))
}

/// The results ingest URL for `step` of `run`:
/// `{base}/v1/runs/{run}/steps/{step}/results`, each one percent-encoded
/// path segment ([`scarab_pipeline::url_path_segment`]). `step` is the step's
/// key when it has one (a key is plain base32 and needs no encoding); the
/// authored id, encoded, otherwise.
fn results_ingest_url(base: &str, run: &str, step: &str) -> String {
    format!(
        "{}/v1/runs/{}/steps/{}/results",
        base.trim_end_matches('/'),
        scarab_pipeline::url_path_segment(run),
        scarab_pipeline::url_path_segment(step)
    )
}

/// The trusted results-egress sidecar (ADR-0042). A native sidecar sharing the
/// results volume, carrying the fence-scoped token and the results API URL, that
/// drains `/scarab/results` with a confirmed write after the step exits. The
/// token is `HMAC-SHA256(secret, "{run}:{step}:{attempt}")` — minted here (via
/// `sign_hex`, the same helper the server verifies with) and held only by this
/// container, never the untrusted step.
fn egress_sidecar(
    step: &StepRun,
    attempt: &str,
    results_mount: &VolumeMount,
    egress: &ResultsEgress,
) -> Container {
    let message = format!("{}:{}:{}", step.run.0, step.step.0, attempt);
    let token = scarab_forge_github::sign_hex(&egress.token_secret, message.as_bytes());
    // The token signs the authored step id. The URL names the step by its
    // key, which the server resolves to the step before it checks the
    // token: an authored id such as `amd64/image` needs a `%2F` that a proxy
    // in front of the server may rewrite to `/`. A step without a key (one
    // launched from an outbox message written before keys) falls back to
    // its id, percent-encoded.
    let segment = step.key.as_deref().unwrap_or(&step.step.0);
    let url = results_ingest_url(&egress.base_url, &step.run.0, segment);
    let env = vec![
        env_var("SCARAB_RESULTS", RESULTS_MOUNT_PATH),
        env_var("SCARAB_RESULTS_URL", &url),
        env_var("SCARAB_RESULTS_TOKEN", &token),
        env_var("SCARAB_ATTEMPT", attempt),
    ];
    Container {
        name: RESULTS_EGRESS_CONTAINER.to_string(),
        image: Some(egress.sidecar_image.clone()),
        // Native sidecar: an initContainer that keeps running alongside the step.
        restart_policy: Some("Always".to_string()),
        env: Some(env),
        resources: Some(results_egress_resources()),
        // Read-only view of the step's results.
        volume_mounts: Some(vec![VolumeMount {
            read_only: Some(true),
            ..results_mount.clone()
        }]),
        // The sidecar image's entrypoint (`scarab-results-egress.sh`, an sh +
        // curl + jq script; see docker/sidecar) performs the drain + confirmed
        // POST on shutdown; the command is left to the image.
        ..Default::default()
    }
}

/// Turn off the kubelet's `$(VAR)` expansion on a Pod Scarab built, so every
/// string reaches the container as rendered (see
/// [`scarab_k8s_expansion::pass_through_k8s_expansion`]). Applied once to each
/// Pod: [`build_pod`], [`build_service_pod`] and [`build_debug_pod`]. The
/// operator's placement overlay (ADR-0055) is merged after this and keeps
/// Kubernetes' own rules.
fn pass_through_k8s_expansion(pod: &mut Pod) {
    if let Some(spec) = pod.spec.as_mut() {
        scarab_k8s_expansion::pass_through_k8s_expansion(spec);
    }
}

fn env_var(name: &str, value: &str) -> EnvVar {
    EnvVar {
        name: name.to_string(),
        value: Some(value.to_string()),
        value_from: None,
    }
}

/// The container `SecurityContext` for a step (ADR-0039): a hardened, Kubernetes
/// "restricted"-equivalent **baseline** — `runAsNonRoot`, drop **ALL**
/// capabilities, `RuntimeDefault` seccomp, `allowPrivilegeEscalation: false` — on
/// top of which only the **admitted** grants on `spec` are applied. Anything not
/// admitted stays at the baseline (fail-closed); the executor never escalates
/// beyond what admission blessed.
fn step_security_context(spec: &StepSpec) -> SecurityContext {
    SecurityContext {
        // Baseline non-root; only an admitted `run_as_root` opts out (and then we
        // pin uid 0 explicitly). A Step's own non-zero `run_as_user` is pinned
        // under `runAsNonRoot`, so a stored uid 0 that reached here without the
        // grant fails to start rather than run as root.
        run_as_non_root: Some(!spec.run_as_root),
        run_as_user: if spec.run_as_root {
            Some(0)
        } else {
            spec.run_as_user.map(i64::from)
        },
        // Baseline drops everything; admitted capabilities are added back.
        capabilities: Some(Capabilities {
            drop: Some(vec!["ALL".to_string()]),
            add: (!spec.add_capabilities.is_empty()).then(|| spec.add_capabilities.clone()),
        }),
        // Privilege escalation stays off unless the container is privileged.
        allow_privilege_escalation: Some(spec.privileged),
        privileged: Some(spec.privileged),
        seccomp_profile: Some(SeccompProfile {
            type_: "RuntimeDefault".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Name prefix for a sidecar service container (ADR-0058); the index makes each
/// service in a Step deterministic and unique (`service-0`, `service-1`, …).
const SERVICE_CONTAINER_PREFIX: &str = "service-";

/// Build the native-sidecar [`Container`] for a declared service (ADR-0058): an
/// `initContainer` with `restartPolicy: Always` co-located in the step's Pod
/// (localhost-reachable), its readiness probe wired as the **startupProbe** so
/// the main step container is held until the service is ready.
fn service_sidecar(index: usize, svc: &scarab_pipeline::ServiceSpec) -> Container {
    Container {
        name: format!("{SERVICE_CONTAINER_PREFIX}{index}"),
        image: Some(svc.image.clone()),
        command: (!svc.command.is_empty()).then(|| svc.command.clone()),
        args: (!svc.args.is_empty()).then(|| svc.args.clone()),
        env: (!svc.env.is_empty()).then(|| svc.env.iter().map(|(k, v)| env_var(k, v)).collect()),
        ports: (!svc.ports.is_empty()).then(|| {
            svc.ports
                .iter()
                .map(|p| ContainerPort {
                    container_port: *p as i32,
                    ..Default::default()
                })
                .collect()
        }),
        // Native sidecar: starts alongside the step and is terminated by the
        // kubelet after the main container exits — its lifecycle is the Step's
        // (fenced by inheritance, ADR-0058), dying with the Pod on every Attempt.
        restart_policy: Some("Always".to_string()),
        startup_probe: service_startup_probe(svc),
        security_context: Some(service_security_context(svc)),
        ..Default::default()
    }
}

/// The `startupProbe` for a service sidecar (ADR-0058), derived from its `ready:`
/// probe: `tcp` (the default — a TCP-connect on the first declared port when
/// `ready:` is omitted), `exec`, or `http`. Returns `None` when there is nothing
/// to gate on (no probe and no declared port), so the main container starts
/// immediately alongside the sidecar.
fn service_startup_probe(svc: &scarab_pipeline::ServiceSpec) -> Option<Probe> {
    let (tcp, exec, http) = match &svc.ready {
        Some(ready) if !ready.exec.is_empty() => (None, Some(ready.exec.clone()), None),
        Some(ready) if ready.http.is_some() => {
            let h = ready.http.as_ref().unwrap();
            (None, None, Some((h.port, h.path.clone())))
        }
        Some(ready) if ready.tcp.is_some() => (ready.tcp, None, None),
        // No `ready:` (or an empty one): default to a TCP-connect on the first
        // declared port.
        _ => (svc.ports.first().copied(), None, None),
    };
    if tcp.is_none() && exec.is_none() && http.is_none() {
        return None;
    }
    Some(Probe {
        tcp_socket: tcp.map(|p| TCPSocketAction {
            port: IntOrString::Int(p as i32),
            host: None,
        }),
        exec: exec.map(|command| ExecAction {
            command: Some(command),
        }),
        http_get: http.map(|(p, path)| HTTPGetAction {
            port: IntOrString::Int(p as i32),
            path: Some(path),
            ..Default::default()
        }),
        // Poll briskly but allow a generous startup window (the durable
        // "wait until healthy", not a fixed sleep): ~2 minutes before failing.
        period_seconds: Some(2),
        failure_threshold: Some(60),
        timeout_seconds: Some(2),
        ..Default::default()
    })
}

/// The `SecurityContext` for a sidecar/standalone service container (ADR-0058):
/// the same hardened ADR-0039 "restricted" baseline as a step container —
/// `runAsNonRoot`, drop **ALL** capabilities, `RuntimeDefault` seccomp, no
/// privilege escalation. Non-root **by default**: when `run_as_user` pins the
/// image's built-in service uid, it becomes the container `runAsUser`/`runAsGroup`
/// (the builders deliver the pinned gid at Pod level per topology — see
/// [`service_pinned_gid`]). Only the service's own **self-service** `run-as-root` grant opts
/// out (root inside the caps-dropped, unprivileged, seccomp-confined sandbox does
/// not escape it); governed `add-capabilities`/`privileged`, which are keyed on
/// the *service* image digest, are not applied here (fail-closed — a later slice).
///
/// `run_as_user: 0` is the same root request as `run_as_root`
/// ([`ServiceSpec::runs_as_root`](scarab_pipeline::ServiceSpec::runs_as_root)),
/// so a uid 0 never reaches the kubelet under `runAsNonRoot`.
fn service_security_context(svc: &scarab_pipeline::ServiceSpec) -> SecurityContext {
    let (run_as_user, run_as_root) = (svc.run_as_user, svc.runs_as_root());
    SecurityContext {
        run_as_non_root: Some(!run_as_root),
        // Root escape hatch pins uid 0; otherwise pin the author-supplied non-root
        // service uid/gid when given (else the image's own built-in user must be
        // non-root to satisfy `runAsNonRoot`).
        run_as_user: if run_as_root {
            Some(0)
        } else {
            run_as_user.map(|u| u as i64)
        },
        run_as_group: (!run_as_root)
            .then_some(run_as_user)
            .flatten()
            .map(|u| u as i64),
        capabilities: Some(Capabilities {
            drop: Some(vec!["ALL".to_string()]),
            add: None,
        }),
        allow_privilege_escalation: Some(false),
        privileged: Some(false),
        seccomp_profile: Some(SeccompProfile {
            type_: "RuntimeDefault".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The gid a non-root service pins (ADR-0058) — `Some` only when the service
/// pins a non-root uid and is not the root escape hatch. How it is delivered is
/// the builder's call, per topology: a **standalone** shared-service Pod (no
/// workspace, no other tenants) keeps it as the Pod `fsGroup`, so any future
/// fsGroup-supporting volume would land group-writable — today that Pod mounts
/// none, so the setting is inert; a **step Pod** puts it in
/// `supplementalGroups` only, because there the `fsGroup` is the workspace's
/// contract (`WORKSPACE_GID`) and a sidecar mounts no volumes of its own
/// (git-bug 908f534).
fn service_pinned_gid(svc: &scarab_pipeline::ServiceSpec) -> Option<i64> {
    (!svc.runs_as_root())
        .then_some(svc.run_as_user)
        .flatten()
        .map(|u| u as i64)
}

// ---------------------------------------------------------------------------
// Shared services (ADR-0058): a Run-scoped standalone Pod + k8s Service (cluster
// DNS `<name>:<port>`) + a NetworkPolicy scoping reachability to opt-in Pods.
// These builders are pure (no client), so they are unit-tested against the typed
// specs with no live cluster; the `Executor` impl creates/deletes them.
// ---------------------------------------------------------------------------

/// Treat a create that 409s (already exists) as success — launch is idempotent
/// on the service fence, so a re-drive adopts the existing object.
fn adopt_conflict<T>(r: Result<T, kube::Error>) -> Result<(), ExecError> {
    match r {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(ae)) if ae.code == 409 => Ok(()),
        Err(e) => Err(ExecError::Launch(e.to_string())),
    }
}

/// Treat a delete that 404s (already gone) as success — teardown is idempotent.
fn ignore_missing<T>(r: Result<T, kube::Error>) -> Result<(), ExecError> {
    match r {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(ae)) if ae.code == 404 => Ok(()),
        Err(e) => Err(ExecError::Other(e.to_string())),
    }
}

/// The k8s object name for a shared service's Pod / NetworkPolicy in a run's
/// namespace: `scarab-svc-<name>-<runhash>-t<take>`. Keyed on `{run, name, take}`
/// — the ADR-0058 instance key. This executor pins ONE fixed namespace for every
/// Take (not a namespace-per-Take substrate), so a human Rerun advances the Take
/// while the prior Take's Pod is still terminating in the SAME namespace. A
/// Take-agnostic name would collide: `pods.create` for the fresh Take would 409
/// onto the terminating prior Pod, `adopt_conflict` would swallow it, no fresh
/// Pod would be born, and readiness would never resolve → the service fails-closed
/// on a Rerun even though it ran fine earlier. Folding the Take in makes each
/// generation's resources distinct so the races never touch.
///
/// The `take` is folded into the hash (so distinctness holds for ANY i64) AND a
/// human-readable `-t<take>` suffix is appended; the whole thing is truncated to
/// the 63-char DNS-1123 label limit (the hash guarantees uniqueness even if the
/// suffix is clipped for an absurdly large take). DNS-1123-safe, ≤63 chars.
fn service_resource_name(run: &str, name: &str, take: i64) -> String {
    let hash = fnv1a(&format!("{run}\u{0}{take}"));
    let slug = truncate(&sanitize_dns(name), 30);
    truncate(&format!("scarab-svc-{slug}-{hash:08x}-t{take}"), 63)
}

/// The opt-in label key a Step's Pod carries for shared service `name` (ADR-0058)
/// — the selector a service's NetworkPolicy ingress rule matches. `scarab.io/`
/// prefixed and name-scoped so distinct services get distinct holes.
fn service_uses_label(name: &str) -> String {
    format!("scarab.io/uses.{}", sanitize_label(name))
}

/// Labels stamped on a shared service's Pod/Service/NetworkPolicy — the anchor
/// the Service selector, the NetworkPolicy podSelector, and teardown-by-label all
/// key on. `scarab.io/service` names the instance within the run.
fn service_labels(run: &str, name: &str) -> std::collections::BTreeMap<String, String> {
    std::collections::BTreeMap::from([
        (
            "app.kubernetes.io/managed-by".to_string(),
            "scarab".to_string(),
        ),
        ("scarab.io/run".to_string(), sanitize_label(run)),
        ("scarab.io/service".to_string(), sanitize_label(name)),
    ])
}

/// Build the standalone **service Pod** for a shared service (ADR-0058): the
/// service image runs as the Pod's single main container (not a sidecar), under
/// the ADR-0039 restricted baseline (reusing the slice-1 security context). Its
/// `ready:` probe becomes the container's **readinessProbe** so the k8s Service
/// only routes once it is ready — the same builder slice-1 uses for a sidecar's
/// startupProbe. `restartPolicy: Always` keeps a flaky service alive; the run's
/// teardown removes it.
pub fn build_service_pod(
    run: &str,
    name: &str,
    take: i64,
    namespace: &str,
    svc: &scarab_pipeline::ServiceSpec,
) -> Pod {
    let container = Container {
        name: SERVICE_POD_CONTAINER.to_string(),
        image: Some(svc.image.clone()),
        command: (!svc.command.is_empty()).then(|| svc.command.clone()),
        args: (!svc.args.is_empty()).then(|| svc.args.clone()),
        env: (!svc.env.is_empty()).then(|| svc.env.iter().map(|(k, v)| env_var(k, v)).collect()),
        ports: (!svc.ports.is_empty()).then(|| {
            svc.ports
                .iter()
                .map(|p| ContainerPort {
                    container_port: *p as i32,
                    ..Default::default()
                })
                .collect()
        }),
        readiness_probe: service_startup_probe(svc),
        security_context: Some(service_security_context(svc)),
        ..Default::default()
    };
    let mut pod = Pod {
        metadata: ObjectMeta {
            name: Some(service_resource_name(run, name, take)),
            namespace: Some(namespace.to_string()),
            labels: Some({
                let mut labels = service_labels(run, name);
                labels.insert(VALUE_LEDGER_LABEL.to_string(), "1".to_string());
                labels
            }),
            ..Default::default()
        },
        spec: Some(PodSpec {
            containers: vec![container],
            // A standalone backing service is long-lived within the run; keep it
            // up on crash (teardown, not exit, ends it).
            restart_policy: Some("Always".to_string()),
            // Runs an author's image; it gets no API token (git-bug b29cb9b).
            automount_service_account_token: Some(false),
            // Non-root default (ADR-0058): a pinned uid keeps a matching
            // Pod-level fsGroup so any future fsGroup-supporting volume would
            // land group-writable. Today this Pod mounts no volumes at all —
            // the service's scratch (e.g. postgres PGDATA) is its image's own
            // writable layer, which fsGroup never touches — so the setting is
            // inert (git-bug 908f534). None when root or no uid pinned.
            security_context: service_pinned_gid(svc).map(|g| {
                k8s_openapi::api::core::v1::PodSecurityContext {
                    fs_group: Some(g),
                    ..Default::default()
                }
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    pass_through_k8s_expansion(&mut pod);
    pod
}

/// Build the **k8s Service** for a shared service (ADR-0058): a stable cluster
/// DNS name equal to the declared service `name`, so opt-in Pods reach it at
/// `<name>:<port>`. Its selector targets the service Pod's labels.
///
/// Deliberately NOT Take-scoped (unlike the Pod / NetworkPolicy): the object name
/// is the declared DNS name and MUST stay stable across Reruns or `<name>:<port>`
/// would stop resolving for consuming steps. Its `{run, name}` selector matches
/// every Take's service Pod, so as a stale Take's Pod drains the Service simply
/// converges on the live Take's Pod. Recreation across Takes is idempotent
/// (`adopt_conflict`).
pub fn build_service(run: &str, name: &str, namespace: &str, ports: &[u16]) -> Service {
    Service {
        metadata: ObjectMeta {
            // The Service object name IS the declared name → DNS `<name>:<port>`.
            name: Some(sanitize_dns(name)),
            namespace: Some(namespace.to_string()),
            labels: Some(service_labels(run, name)),
            ..Default::default()
        },
        spec: Some(ServiceSpec {
            selector: Some(service_labels(run, name)),
            ports: Some(
                ports
                    .iter()
                    .map(|p| ServicePort {
                        port: *p as i32,
                        target_port: Some(IntOrString::Int(*p as i32)),
                        protocol: Some("TCP".to_string()),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Build the **NetworkPolicy** for a shared service (ADR-0058): default-deny
/// ingress to the service Pod, with a single rule admitting only Pods **in the
/// same run** that carry the service's opt-in label ([`service_uses_label`]).
/// Non-opt-in Pods (and Pods of other runs) cannot reach it — the least-privilege
/// hole `uses:` scopes.
pub fn build_network_policy(
    run: &str,
    name: &str,
    take: i64,
    namespace: &str,
    ports: &[u16],
) -> NetworkPolicy {
    let peer = NetworkPolicyPeer {
        pod_selector: Some(LabelSelector {
            match_labels: Some(std::collections::BTreeMap::from([
                ("scarab.io/run".to_string(), sanitize_label(run)),
                (service_uses_label(name), "true".to_string()),
            ])),
            ..Default::default()
        }),
        ..Default::default()
    };
    NetworkPolicy {
        metadata: ObjectMeta {
            name: Some(service_resource_name(run, name, take)),
            namespace: Some(namespace.to_string()),
            labels: Some(service_labels(run, name)),
            ..Default::default()
        },
        spec: Some(NetworkPolicySpec {
            // Selects the service Pod (the policy target).
            pod_selector: Some(LabelSelector {
                match_labels: Some(service_labels(run, name)),
                ..Default::default()
            }),
            policy_types: Some(vec!["Ingress".to_string()]),
            ingress: Some(vec![NetworkPolicyIngressRule {
                from: Some(vec![peer]),
                ports: Some(
                    ports
                        .iter()
                        .map(|p| NetworkPolicyPort {
                            port: Some(IntOrString::Int(*p as i32)),
                            protocol: Some("TCP".to_string()),
                            ..Default::default()
                        })
                        .collect(),
                ),
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Where the registry dockerconfigjson is mounted (`DOCKER_CONFIG` points
/// here); a per-Pod Secret volume — tmpfs on the node, never env (ADR-0018).
const REGISTRY_AUTH_MOUNT_PATH: &str = "/scarab/registry";
const REGISTRY_AUTH_VOLUME: &str = "scarab-registry-auth";
/// The file name inside the mount — what `DOCKER_CONFIG` clients expect.
const REGISTRY_AUTH_KEY: &str = "config.json";

/// The per-Pod Secret carrying the registry dockerconfigjson.
fn registry_secret_name(pod_name: &str) -> String {
    format!("{pod_name}-v-registry")
}

/// Where the per-attempt OIDC federation token is mounted (ADR-0015):
/// a per-Pod Secret volume (tmpfs on the node), pointed at by
/// `SCARAB_OIDC_TOKEN_FILE` — never env, never argv.
const OIDC_TOKEN_MOUNT_PATH: &str = "/scarab/oidc";
const OIDC_TOKEN_VOLUME: &str = "scarab-oidc-token";
const OIDC_TOKEN_KEY: &str = "token";

/// The per-Pod Secret carrying the OIDC token.
fn oidc_secret_name(pod_name: &str) -> String {
    format!("{pod_name}-v-oidc")
}

/// The names of every Secret `pod` references: Secret and projected
/// volumes, `secretKeyRef` and `envFrom` of every container and init
/// container, and image pull Secrets.
#[cfg(test)]
fn pod_secret_names(pod: &Pod) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    let Some(spec) = &pod.spec else {
        return names;
    };
    for volume in spec.volumes.iter().flatten() {
        if let Some(name) = volume.secret.as_ref().and_then(|s| s.secret_name.clone()) {
            names.insert(name);
        }
        let projected = volume.projected.as_ref().and_then(|p| p.sources.as_ref());
        for source in projected.into_iter().flatten() {
            if let Some(secret) = &source.secret {
                names.insert(secret.name.clone());
            }
        }
    }
    let containers = spec
        .containers
        .iter()
        .chain(spec.init_containers.iter().flatten());
    for container in containers {
        for env in container.env.iter().flatten() {
            let from = env
                .value_from
                .as_ref()
                .and_then(|v| v.secret_key_ref.as_ref());
            if let Some(selector) = from {
                names.insert(selector.name.clone());
            }
        }
        for env_from in container.env_from.iter().flatten() {
            if let Some(secret) = &env_from.secret_ref {
                names.insert(secret.name.clone());
            }
        }
    }
    for pull in spec.image_pull_secrets.iter().flatten() {
        names.insert(pull.name.clone());
    }
    names
}

/// The parameters of a followed read of `container`'s log, from its first
/// byte.
fn follow_params(container: &str, from: LogFrom) -> LogParams {
    let LogFrom::Start = from;
    LogParams {
        follow: true,
        container: Some(container.to_string()),
        ..LogParams::default()
    }
}

/// The per-Pod Secret carrying a `registry_auth` Step's dockerconfigjson,
/// or `None` when the launch carries no registry credential.
fn registry_secret(
    pod_name: &str,
    namespace: &str,
    pod: &Pod,
    spec: &StepSpec,
) -> Option<k8s_openapi::api::core::v1::Secret> {
    let config_json = step_registry_dockerconfig(spec)?;
    Some(k8s_openapi::api::core::v1::Secret {
        metadata: pod_owned_meta(registry_secret_name(pod_name), namespace, pod_name, pod),
        string_data: Some(std::collections::BTreeMap::from([(
            REGISTRY_AUTH_KEY.to_string(),
            config_json,
        )])),
        ..Default::default()
    })
}

/// The per-Pod Secret carrying the per-attempt OIDC token, or `None` when
/// the launch carries none.
fn oidc_secret(
    pod_name: &str,
    namespace: &str,
    pod: &Pod,
    spec: &StepSpec,
) -> Option<k8s_openapi::api::core::v1::Secret> {
    let token = spec.oidc_token.as_ref()?;
    Some(k8s_openapi::api::core::v1::Secret {
        metadata: pod_owned_meta(oidc_secret_name(pod_name), namespace, pod_name, pod),
        string_data: Some(std::collections::BTreeMap::from([(
            OIDC_TOKEN_KEY.to_string(),
            token.clone(),
        )])),
        ..Default::default()
    })
}

/// Metadata for a per-Pod object named `name`: owner-referenced to the Pod
/// (when it has a uid), so it is garbage-collected with it.
fn pod_owned_meta(name: String, namespace: &str, pod_name: &str, pod: &Pod) -> ObjectMeta {
    ObjectMeta {
        name: Some(name),
        namespace: Some(namespace.to_string()),
        owner_references: pod.metadata.uid.clone().map(|uid| {
            vec![
                k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
                    api_version: "v1".into(),
                    kind: "Pod".into(),
                    name: pod_name.to_string(),
                    uid,
                    ..Default::default()
                },
            ]
        }),
        ..Default::default()
    }
}

/// The security context of a `rootless-buildkit` sandbox: rootless BuildKit
/// needs a non-root uid with an unconfined seccomp profile (user-namespace
/// worker), explicitly NOT privileged, and never the author's request (the
/// compiler and [`sandbox_is_launchable`] refuse a grant beside it).
fn sandbox_security_context() -> SecurityContext {
    SecurityContext {
        privileged: Some(false),
        allow_privilege_escalation: Some(true), // setuid newuidmap needs it
        run_as_non_root: Some(true),
        run_as_user: Some(1000),
        seccomp_profile: Some(SeccompProfile {
            type_: "Unconfined".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The dockerconfigjson for a `registry_auth` Step's Pod (ADR-0018), if the
/// launch resolved one.
fn step_registry_dockerconfig(spec: &StepSpec) -> Option<String> {
    spec.registry_auth
        .as_ref()
        .and_then(|r| registry_dockerconfig(r.registry_auth_json.as_ref(), r.derived_auth.as_ref()))
}

/// A registry dockerconfigjson (ADR-0018): the scoped secret's JSON
/// verbatim when present, else synthesized from the forge-derived
/// credential, which names only that credential's registry.
fn registry_dockerconfig(
    json: Option<&String>,
    derived: Option<&scarab_engine::RegistryCredential>,
) -> Option<String> {
    if let Some(json) = json {
        return Some(json.clone());
    }
    derived.map(|cred| {
        use base64::Engine;
        let auth = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", cred.username, cred.token));
        serde_json::json!({ "auths": { cred.registry.clone(): { "auth": auth } } }).to_string()
    })
}

/// Map a Pod's observed status to the domain [`ExecState`]. For a
/// `restartPolicy: Never` Pod the phase is terminal on completion; the exit code
/// is lifted from the container's terminated state, and every terminal failure
/// carries a [`FailureClass`] (ADR-0047) — only this adapter sees the execution
/// conditions around the opaque step, so only it can classify.
pub fn pod_state(pod: &Pod) -> ExecState {
    let phase = pod
        .status
        .as_ref()
        .and_then(|s| s.phase.as_deref())
        .unwrap_or("Pending");
    match phase {
        "Succeeded" => ExecState::Succeeded,
        "Failed" => {
            let exit_code = container_exit_code(pod);
            // ADR-0061 s3-feed: the fetcher can FAIL, where the `busybox` doorstop
            // it replaced structurally could not. A Step whose workspace was never
            // provisioned has no step-container verdict at all, so without this the
            // Pod would fall into the "no verdict yet, defer" branch below and stay
            // `Pending` until the engine's timeout backstop — an hour, by default,
            // for a failure we already know about.
            //
            // The class comes from the fetcher's exit code (ticket e140121,
            // `classify_fetch_exit`): transient/auth failures are
            // `Infra { never_started: true }` — the Step's main process never
            // ran, so no side effect is possible, and a bounded retry may land
            // on a node (or a moment) that can reach the service — while a
            // permanently-missing snapshot is `MissingInputs` (one attempt,
            // run Failed, Rerun/Retry named) and env/skew is `Config`.
            if let Some((fetch_exit, fetch_message)) = workspace_fetch_failed(pod) {
                if exit_code.is_none() {
                    let (class, cause) = classify_fetch_exit(fetch_exit, fetch_message.as_deref());
                    return ExecState::Failed {
                        exit_code: None,
                        class,
                        cause: Some(cause),
                    };
                }
            }
            // A just-killed Pod can surface `phase: Failed` BEFORE the kubelet
            // finishes writing the verdict — no status reason, no terminated
            // container state (observed on k3s enforcing
            // activeDeadlineSeconds). Classifying that snapshot would misread
            // a timeout as never-started infra. A Failed phase never reverts,
            // so defer and classify on the next poll, when the settled status
            // (e.g. `reason: DeadlineExceeded`) has landed. While deferring,
            // report Running if the step container ever started and Pending
            // only if it did not: the engine reads Pending as "the step has
            // not started" and fails an attempt still Pending at its
            // provisioning deadline as never started, which is auto-retried
            // (git-bug cfb5edb). A step that ran must instead fall to its
            // timeout, which is not.
            let reason = pod.status.as_ref().and_then(|s| s.reason.as_deref());
            // `ContainerStatusUnknown` means the kubelet could not locate the
            // container when the Pod was killed — its exit code (137) is
            // synthesized, not the step's verdict.
            let synthetic =
                step_terminated_reason(pod).as_deref() == Some("ContainerStatusUnknown");
            let no_verdict = exit_code.is_none() && step_terminated_reason(pod).is_none();
            if reason.is_none() && (no_verdict || synthetic) {
                return if step_container_started(pod) {
                    ExecState::Running
                } else {
                    ExecState::Pending
                };
            }
            let (class, cause) = classify_failed_pod(pod, exit_code);
            ExecState::Failed {
                exit_code,
                class,
                cause,
            }
        }
        "Running" => ExecState::Running,
        // "Unknown" means the node stopped reporting — the backend lost it.
        // Conservatively post-start (ADR-0047): can't prove it never ran.
        "Unknown" => ExecState::Lost,
        // A Pending Pod is normally still scheduling or pulling — but some
        // states are terminal-while-Pending: a container `waiting` reason the
        // kubelet can never recover from (bad config, unpullable image), or a
        // scheduler verdict of Unschedulable. Such a Pod stays Pending forever,
        // hanging the run, so surface it now (ADR-0047). The main process never
        // ran, so no side effect is possible; the class splits by whether the
        // rejection is permanent (`Config`, fail fast) or possibly transient
        // (`Infra { never_started }`, bounded auto-retry).
        _ => {
            // Also checked while Pending: an init container that exited non-zero
            // under `restartPolicy: Never` is never retried by the kubelet, so
            // there is nothing to wait for even before the phase flips to Failed.
            if let Some((fetch_exit, fetch_message)) = workspace_fetch_failed(pod) {
                let (class, cause) = classify_fetch_exit(fetch_exit, fetch_message.as_deref());
                ExecState::Failed {
                    exit_code: None,
                    class,
                    cause: Some(cause),
                }
            } else if let Some((class, cause)) = terminal_waiting_class(pod) {
                ExecState::Failed {
                    exit_code: None,
                    class,
                    cause: Some(cause),
                }
            } else if let Some(cause) = is_unschedulable(pod) {
                ExecState::Failed {
                    exit_code: None,
                    class: FailureClass::Infra {
                        never_started: true,
                    },
                    cause: Some(cause),
                }
            } else {
                ExecState::Pending
            }
        }
    }
}

/// The Pod's own account of why it is not running yet, or `None` when it has
/// nothing noteworthy to say (ADR-0068).
///
/// Pure over a `Pod` on purpose: the same fixture-driven testability as
/// [`pod_state`], and — more importantly — the observer must never be able to
/// change a verdict. This reads status only.
///
/// Ordering is by how *actionable* the condition is, not by severity: a
/// scheduler rejection explains everything downstream of it, so it wins over a
/// container that is merely still waiting to be created.
pub fn pod_infra_condition(pod: &Pod) -> Option<InfraCondition> {
    // Never scheduled: nothing else about this Pod is meaningful yet.
    if let Some(c) = pod
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten()
        .find(|c| c.type_ == "PodScheduled" && c.status == "False")
    {
        return Some(InfraCondition::new(
            c.reason.clone().unwrap_or_else(|| "NotScheduled".into()),
            c.message.clone().map(|m| truncate_message(&m)),
        ));
    }
    let status = pod.status.as_ref()?;
    // A container the kubelet cannot get to Running. Reported whether or not it
    // is terminal: a *benign* `ContainerCreating` that never ends is precisely
    // the case with no terminal classifier at all, which today burns the full
    // step timeout in silence. The observer's job is to make the waiting
    // visible; deciding it is fatal remains `pod_state`'s.
    for w in status
        .init_container_statuses
        .iter()
        .flatten()
        .chain(status.container_statuses.iter().flatten())
        .filter_map(|c| c.state.as_ref()?.waiting.as_ref())
    {
        let Some(reason) = w.reason.as_deref() else {
            continue;
        };
        return Some(InfraCondition::new(
            reason,
            w.message.clone().map(|m| truncate_message(&m)),
        ));
    }
    None
}

/// When the Pod was bound to a node: its `PodScheduled=True` condition's
/// transition time. `None` while it is unscheduled.
fn pod_scheduled_at(pod: &Pod) -> Option<k8s_openapi::jiff::Timestamp> {
    pod.status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|c| c.type_ == "PodScheduled" && c.status == "True")?
        .last_transition_time
        .as_ref()
        .map(|t| t.0)
}

/// When a Kubernetes Event last fired. A core/v1 `lastTimestamp` is unset on
/// events written through `events.k8s.io/v1` (the scheduler's
/// `FailedScheduling` is one), which carry `series.lastObservedTime` or
/// `eventTime` instead.
fn event_last_seen(e: &k8s_openapi::api::core::v1::Event) -> Option<k8s_openapi::jiff::Timestamp> {
    e.last_timestamp
        .as_ref()
        .map(|t| t.0)
        .or_else(|| e.series.as_ref()?.last_observed_time.as_ref().map(|t| t.0))
        .or_else(|| e.event_time.as_ref().map(|t| t.0))
        .or_else(|| e.first_timestamp.as_ref().map(|t| t.0))
}

/// The message of the newest `Warning` Event about a Pod, bounded — the
/// message for an infra condition whose Pod status gave none.
///
/// Once the Pod is scheduled (`scheduled_at` is `Some`), a scheduler event
/// describes a wait that is over. Without this filter a Pod that was
/// `Unschedulable` and then sat in `PodInitializing` reported the scheduler's
/// "0/14 nodes are available" sentence under the `PodInitializing` reason,
/// since that stale `FailedScheduling` was still the newest Warning. So after
/// scheduling, `FailedScheduling` events and any event last seen before the
/// Pod was bound are dropped.
fn latest_warning_message(
    events: Vec<k8s_openapi::api::core::v1::Event>,
    scheduled_at: Option<k8s_openapi::jiff::Timestamp>,
) -> Option<String> {
    // Newest wins: a Pod that failed to schedule and then failed to mount
    // should report the mount, and the API does not guarantee list order.
    events
        .into_iter()
        .filter(|e| e.type_.as_deref() == Some("Warning"))
        .filter(|e| e.message.as_deref().is_some_and(|m| !m.trim().is_empty()))
        .filter(|e| match scheduled_at {
            None => true,
            Some(bound) => {
                e.reason.as_deref() != Some("FailedScheduling")
                    && event_last_seen(e).is_some_and(|seen| seen >= bound)
            }
        })
        .max_by_key(event_last_seen)
        .and_then(|e| e.message)
        .map(|m| truncate_message(m.trim()))
}

/// Classify a `phase: Failed` Pod (ADR-0047).
///
/// Order matters: the kubelet's own verdicts (deadline, eviction, OOM-kill)
/// take precedence over the container exit code — an OOM-killed container also
/// reports exit 137, but the *platform* killed it, not the step's own logic.
fn classify_failed_pod(pod: &Pod, exit_code: Option<i32>) -> (FailureClass, Option<String>) {
    // The Pod's own `message` accompanies its `reason` (an eviction names the
    // resource that ran out); the step container's terminated `message` carries
    // the kubelet's account of the kill.
    let pod_message = pod.status.as_ref().and_then(|s| s.message.as_deref());
    let pod_reason = pod.status.as_ref().and_then(|s| s.reason.as_deref());
    match pod_reason {
        // activeDeadlineSeconds elapsed — the kubelet killed the Pod.
        Some("DeadlineExceeded") => {
            return (
                deadline_class(pod),
                Some(render_cause("DeadlineExceeded", pod_message)),
            )
        }
        // Evicted: infra reclaimed the Pod. Whether a side effect is possible
        // depends on whether the step's process had started.
        Some("Evicted") => {
            return (
                FailureClass::Infra {
                    never_started: !step_container_started(pod),
                },
                Some(render_cause("Evicted", pod_message)),
            )
        }
        _ => {}
    }
    // The platform OOM-killed the started process: post-start infra.
    if step_terminated_reason(pod).as_deref() == Some("OOMKilled") {
        return (
            FailureClass::Infra {
                never_started: false,
            },
            Some(render_cause(
                "OOMKilled",
                Some("the step container exceeded its memory limit and was killed by the kernel"),
            )),
        );
    }
    // `reason: DeadlineExceeded` can propagate a beat AFTER the kubelet kills
    // the containers (observed on k3s: the first Failed observation carries
    // only the SIGKILL exit 137). The Pod itself is authoritative: if it
    // outlived its own spec'd deadline, the kill is a timeout — never the
    // step's verdict.
    if outlived_deadline(pod, unix_now_secs()) {
        return (
            deadline_class(pod),
            Some(render_cause(
                "DeadlineExceeded",
                Some("the Pod outlived its activeDeadlineSeconds"),
            )),
        );
    }
    match exit_code {
        // The step's own code produced a verdict — its own logs are the
        // evidence, so there is no infra cause to add.
        Some(_) => (FailureClass::Step, None),
        // Failed with no exit code: the container never produced a verdict —
        // infra, with side-effect possibility keyed on whether it started.
        None => (
            FailureClass::Infra {
                never_started: !step_container_started(pod),
            },
            Some(render_cause(
                "NoVerdict",
                Some("the Pod failed without the step container reporting an exit code"),
            )),
        ),
    }
}

/// The Pod's `activeDeadlineSeconds` for a step timeout of `timeout_secs`:
/// the engine's provisioning deadline plus the timeout (git-bug cfb5edb).
fn pod_deadline_secs(timeout_secs: u32) -> u32 {
    timeout_secs.saturating_add(scarab_engine::PROVISIONING_DEADLINE_SECS)
}

/// The class of a Pod killed at its `activeDeadlineSeconds`. The deadline
/// covers provisioning as well as the step (see [`pod_deadline_secs`]), so a
/// Pod whose step container never ran did not time out: it never started.
fn deadline_class(pod: &Pod) -> FailureClass {
    if step_container_started(pod) {
        FailureClass::Timeout
    } else {
        FailureClass::Infra {
            never_started: true,
        }
    }
}

/// True if the Pod ran past its own `activeDeadlineSeconds` — the
/// deterministic timeout signal, independent of the (sometimes-late)
/// `DeadlineExceeded` status reason.
///
/// `now` is unix seconds from [`unix_secs`], which fails closed: a broken
/// (pre-epoch) clock reads as `i64::MIN`, so no Pod looks overdue on it
/// (git-bug 4855bb0). The subtraction saturates for the same reason.
fn outlived_deadline(pod: &Pod, now: i64) -> bool {
    let Some(deadline) = pod.spec.as_ref().and_then(|s| s.active_deadline_seconds) else {
        return false;
    };
    let Some(start) = pod.status.as_ref().and_then(|s| s.start_time.as_ref()) else {
        return false;
    };
    now.saturating_sub(start.0.as_second()) >= deadline
}

/// True once the step container's main process has (ever) started: a running
/// or terminated state now, a prior terminated state, or the kubelet's
/// `started` flag. Point-in-time observations of an evicted/failed Pod retain
/// these fields, so this distinguishes never-started from post-start.
fn step_container_started(pod: &Pod) -> bool {
    let Some(c) = step_container_status(pod) else {
        return false;
    };
    c.started == Some(true)
        || c.state
            .as_ref()
            .is_some_and(|s| s.running.is_some() || s.terminated.is_some())
        || c.last_state
            .as_ref()
            .is_some_and(|s| s.terminated.is_some())
}

/// The workspace fetcher's non-zero exit code, if it failed (ADR-0061 s3-feed).
///
/// Scoped to `scarab-workspace-init` **by name**, and that narrowness is the
/// point: the other entries in `init_container_statuses` are *native sidecars*
/// (the egress barrier, the results sidecar, `service-*`), which the kubelet
/// terminates when the Pod ends and which routinely exit non-zero (137) while the
/// Step itself succeeded or failed on its own terms. Treating any non-zero init
/// container as a provisioning failure would report `never_started: true` for a
/// Step that had in fact run — the exact misclassification `never_started` exists
/// to prevent (ADR-0047: it is what tells the engine whether a side effect was
/// possible).
///
/// `last_state` is consulted too, so a status snapshot taken after the Pod moved
/// on still yields the verdict.
/// Map a failed workspace fetcher's exit code to a failure class + cause
/// (ticket e140121) — the executor's half of the exit-code table pinned on
/// [`scarab_workspace_client::EXIT_FETCH_TRANSIENT`] and siblings. Runs only
/// after [`workspace_fetch_failed`] said the FETCHER failed, so `exit` is that
/// container's own code, never the step's.
fn classify_fetch_exit(exit: i32, message: Option<&str>) -> (FailureClass, String) {
    match exit {
        // NotFound-only: a LIVE Depot answered 404, so warm, the pack index
        // and the cold archive all miss the snapshot (a cold-tier outage is a
        // 5xx → exit 1). Retrying the identical spec burns pods on content
        // that cannot come back — the old Infra class did exactly that, 3
        // times, then dead-lettered a run the operator could not fix.
        //
        // Rolling-skew window: a wsfetch image from BEFORE the e140121 split
        // exits 2 for its env-missing permanents too, which this arm would
        // misread as evicted content (run Failed, Rerun advice — bounded, but
        // pointing at the wrong remedy). Same rollout rule the drain side
        // already prescribes for its exit codes: publish the matching
        // scarab-wsfetch image BEFORE rolling the control plane.
        code if code == scarab_workspace_client::EXIT_FETCH_MISSING_INPUTS => (
            FailureClass::MissingInputs,
            "an input snapshot was evicted from the workspace service, its pack index \
             and its cold archive (fetch exit 2) — re-running the identical spec cannot \
             re-create it; Rerun/Retry regenerates it (the rerun planner widens to the \
             steps whose snapshots expired, ADR-0061 s5)"
                .to_string(),
        ),
        // Denied: still never-started infra — the retry budget is what mints
        // a fresh fence token (each auto-attempt's token is re-minted with
        // exp = launch + step timeout + 600s grace, capped at 24h), so an
        // expired token heals on the next attempt, while persistent
        // secret-skew exhausts the 3 attempts and dead-letters naming auth.
        code if code == scarab_workspace_client::EXIT_FETCH_DENIED => (
            FailureClass::Infra {
                never_started: true,
            },
            "the workspace service refused this Pod's token (fetch exit 3, 401/403). \
             A fresh attempt mints a fresh fence token (exp = launch + step timeout \
             + 600s grace, capped at 24h), which heals an expired one; if all \
             attempts fail THIS way, the workspace token secret is skewed between \
             the control plane and the Depot"
                .to_string(),
        ),
        // Env/skew permanents (previously lumped into exit 2): the fetch
        // container's env is incomplete or the image cannot understand its
        // invocation. Author didn't cause it, but re-launching the identical
        // spec can never succeed — the Config fail-fast is the honest verdict
        // and it names the operator-owned remedy.
        code if code == scarab_workspace_client::EXIT_FETCH_CONFIG => (
            FailureClass::Config,
            "the workspace fetch container refused its own configuration (fetch exit \
             4): required env absent or an invocation this wsfetch image cannot parse \
             — control-plane/image skew or a broken deployment, not the pipeline. \
             Fix the deployment (matching wsfetch image + workspace env), then retry"
                .to_string(),
        ),
        // Fan-in type conflict (ticket 2e1a458): two input snapshots carry
        // the same path as incompatible kinds (directory vs file/symlink —
        // either direction, the symlink case being a closed traversal
        // hazard). Refused by the fetcher BEFORE any write; permanent and
        // author-fixable, so Config — re-launching the identical spec
        // re-refuses identically. The cause carries the fetcher's own
        // termination message, which names the path and both roots.
        //
        // Rollout: aligned with the recorded image-first rule — old wsfetch
        // images never emit 5, and an old control plane reading a new
        // image's 5 lands in the pinned default arm below (bounded infra
        // retry, tolerable).
        code if code == scarab_workspace_client::EXIT_FETCH_INPUT_CONFLICT => (
            FailureClass::Config,
            match message.map(str::trim).filter(|m| !m.is_empty()) {
                Some(cause) => format!(
                    "the step's input workspaces cannot merge (fetch exit 5): {cause}. \
                     Fix the producers (rename one side), or declare `inputs:` to \
                     consume only one of them"
                ),
                None => "the step's input workspaces cannot merge (fetch exit 5): two \
                         inputs carry the same path as incompatible kinds (directory vs \
                         file/symlink). The fetch container's log names the path; fix \
                         the producers, or declare `inputs:` to consume only one of them"
                    .to_string(),
            },
        ),
        // PINNED default (binding amendment 1): exit 1 (transient after the
        // in-Pod retry window) and EVERY unlisted code — 137 (OOM/SIGKILL),
        // signal deaths, codes a newer image might add — stay
        // `Infra { never_started: true }`. This arm PREEMPTS
        // `classify_failed_pod` (the caller returns before reaching it), so
        // narrowing it would silently reclassify kills of the FETCHER; the
        // step's main process never ran either way, so bounded auto-retry is
        // always safe here.
        other => (
            FailureClass::Infra {
                never_started: true,
            },
            format!(
                "workspace fetch init container failed (exit {other}) — the step's \
                 inputs were never provisioned (ADR-0061 s3-feed)"
            ),
        ),
    }
}

/// The workspace fetch init container's terminated state (current or
/// `last_state`, so a snapshot taken after the Pod moved on still yields the
/// verdict), whatever its exit code. The single source for both readers: the
/// failure classifier ([`workspace_fetch_failed`]) and the settle-time
/// collision evidence (`Executor::workspace_provisioning`, ticket 2e1a458).
fn workspace_fetch_terminated(
    pod: &Pod,
) -> Option<&k8s_openapi::api::core::v1::ContainerStateTerminated> {
    pod.status
        .as_ref()?
        .init_container_statuses
        .as_ref()?
        .iter()
        .find(|c| c.name == WORKSPACE_INIT_CONTAINER)
        .and_then(|c| {
            c.state
                .as_ref()
                .and_then(|s| s.terminated.as_ref())
                .or_else(|| c.last_state.as_ref().and_then(|s| s.terminated.as_ref()))
        })
}

/// A FAILED fetch: the exit code plus the container's termination message
/// (the fetcher writes its exit-5 cause there — path + both roots — so the
/// verdict can name what conflicted without a log excavation).
fn workspace_fetch_failed(pod: &Pod) -> Option<(i32, Option<String>)> {
    workspace_fetch_terminated(pod)
        .filter(|t| t.exit_code != 0)
        .map(|t| (t.exit_code, t.message.clone()))
}

/// The step container's terminated `reason` (e.g. `OOMKilled`), current or last.
fn step_terminated_reason(pod: &Pod) -> Option<String> {
    let c = step_container_status(pod)?;
    c.state
        .as_ref()
        .and_then(|s| s.terminated.as_ref())
        .or_else(|| c.last_state.as_ref().and_then(|s| s.terminated.as_ref()))
        .and_then(|t| t.reason.clone())
}

/// The step container's status — by name, falling back to the first (mirrors
/// [`container_exit_code`]'s selection).
fn step_container_status(pod: &Pod) -> Option<&k8s_openapi::api::core::v1::ContainerStatus> {
    let statuses = pod.status.as_ref()?.container_statuses.as_ref()?;
    statuses
        .iter()
        .find(|c| c.name == STEP_CONTAINER)
        .or_else(|| statuses.first())
}

/// The Pod annotation holding the seconds an Unschedulable step Pod waits
/// before it fails (git-bug 1166c30). Absent or unreadable: `0`, so a Pod
/// created before the setting existed fails as it did then.
const ANNOTATION_UNSCHEDULABLE_GRACE: &str = "scarab.io/unschedulable-grace-secs";

/// The default for [`K8sExecutor::with_unschedulable_grace_secs`]: long
/// enough for Karpenter or Cluster Autoscaler to launch a node and for it to
/// join (typically 30 to 90 seconds, more for a large instance), short
/// enough that a Pod no node can ever hold fails within minutes.
pub const DEFAULT_UNSCHEDULABLE_GRACE_SECS: u32 = 300;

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

/// `pod` with its Unschedulable grace stamped on as
/// [`ANNOTATION_UNSCHEDULABLE_GRACE`].
fn with_unschedulable_grace(mut pod: Pod, secs: u32) -> Pod {
    pod.metadata
        .annotations
        .get_or_insert_with(Default::default)
        .insert(ANNOTATION_UNSCHEDULABLE_GRACE.to_string(), secs.to_string());
    pod
}

/// Whether `pod` is still Pending only because the scheduler has no node
/// for it yet, and its grace ([`ANNOTATION_UNSCHEDULABLE_GRACE`]) has not
/// run out at `now_secs` (git-bug 1166c30). On an autoscaling cluster
/// Unschedulable is the first state of every Pod that needs a new node, so
/// failing it at once failed every Run on a node pool scaled to zero before
/// the autoscaler could act. Counted from when `PodScheduled` turned False,
/// else from the Pod's creation. A Pod Pending for another terminal reason
/// (a failed workspace fetch, an unpullable image) is not held.
fn unschedulable_within_grace(pod: &Pod, now_secs: i64) -> bool {
    let phase = pod.status.as_ref().and_then(|s| s.phase.as_deref());
    if !matches!(phase, None | Some("Pending"))
        || is_unschedulable(pod).is_none()
        || workspace_fetch_failed(pod).is_some()
        || terminal_waiting_class(pod).is_some()
    {
        return false;
    }
    let grace = pod
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(ANNOTATION_UNSCHEDULABLE_GRACE))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    if grace == 0 {
        return false;
    }
    let since = pod
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten()
        .find(|c| c.type_ == "PodScheduled" && c.status == "False")
        .and_then(|c| c.last_transition_time.as_ref())
        .or(pod.metadata.creation_timestamp.as_ref())
        .map(|t| t.0.as_second());
    match since {
        Some(since) => now_secs < since.saturating_add(i64::from(grace)),
        // No time to count from: keep waiting; the engine's provisioning
        // deadline (30 minutes from claim) bounds it.
        None => true,
    }
}

/// True if the scheduler has verdict-ed the Pod `Unschedulable`
/// (`PodScheduled=False`). The Pod would otherwise sit Pending indefinitely;
/// ADR-0047 treats it as never-started infra churn to self-heal via bounded
/// auto-retry, after [`unschedulable_within_grace`] stops holding it.
fn is_unschedulable(pod: &Pod) -> Option<String> {
    pod.status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten()
        .find(|c| {
            c.type_ == "PodScheduled"
                && c.status == "False"
                && c.reason.as_deref() == Some("Unschedulable")
        })
        // The condition's `message` is the whole diagnosis — "0/3 nodes are
        // available: 3 Insufficient cpu" is the answer to the operator's actual
        // question, and it is already in hand here. Dropping it (as this
        // returned-bool predicate used to) is what left a demo box reporting
        // `Infra { never_started: true }` and an empty log pane.
        .map(|c| render_cause("Unschedulable", c.message.as_deref()))
}

/// Classify a container (step or native sidecar) stuck in a `waiting` state the
/// kubelet cannot recover from on its own — these keep the Pod `Pending`
/// indefinitely, so we treat them as terminal rather than waiting forever.
/// Returns `None` when no such reason is present (the Pod is legitimately still
/// scheduling / pulling / initializing).
///
/// The split drives retry policy (ADR-0047):
/// - **Config rejection** (bad securityContext, invalid image name, container-
///   config error) is permanent — re-running the identical spec can never
///   succeed — so it is `Config`: fail fast with a developer verdict, no retry.
/// - **Image-pull** failure can be a transient registry/network blip, so it
///   stays `Infra { never_started }` (bounded auto-retry). A genuinely absent
///   image simply exhausts that budget and dead-letters — an operator concern.
///
/// A config reason is definitive and wins over a co-occurring pull reason.
fn terminal_waiting_class(pod: &Pod) -> Option<(FailureClass, String)> {
    let status = pod.status.as_ref()?;
    let mut pull = None;
    for w in status
        .container_statuses
        .iter()
        .flatten()
        .chain(status.init_container_statuses.iter().flatten())
        .filter_map(|c| c.state.as_ref()?.waiting.as_ref())
    {
        let Some(reason) = w.reason.as_deref() else {
            continue;
        };
        if WAITING_CONFIG.contains(&reason) {
            let cause = render_cause(reason, w.message.as_deref());
            return Some((
                FailureClass::Config,
                with_config_hint(cause, w.message.as_deref()),
            ));
        }
        if WAITING_IMAGE_PULL.contains(&reason) {
            pull = Some((
                FailureClass::Infra {
                    never_started: true,
                },
                render_cause(reason, w.message.as_deref()),
            ));
        }
    }
    pull
}

/// What a step author should change, appended to a config rejection the kubelet
/// words for an operator. A step runs `runAsNonRoot` with no user id of its own
/// (the restricted baseline), and the image's user is never overridden: the
/// kubelet refuses an image whose `USER` is a name, since it cannot check that
/// the name is not root (git-bug c87bc8e).
fn with_config_hint(cause: String, message: Option<&str>) -> String {
    if message.is_some_and(|m| m.contains("non-numeric user")) {
        return format!("{cause} — {NUMERIC_USER_HINT}");
    }
    cause
}

/// The hint for an image whose `USER` is a name.
pub const NUMERIC_USER_HINT: &str = "steps run as non-root, and the kubelet can check only a \
     numeric user: build the image with a numeric non-zero USER (for example `USER 65532`), \
     use an image that has one, or set `security: { run_as_root: true }` where the Environment \
     grants it";

/// Container `waiting` reasons the kubelet can never recover from on its own.
const WAITING_CONFIG: &[&str] = &[
    "CreateContainerConfigError",
    "CreateContainerError",
    "RunContainerError",
    "InvalidImageName",
];
const WAITING_IMAGE_PULL: &[&str] = &["ErrImagePull", "ImagePullBackOff"];

/// Render a backend reason + optional message into the one human line that
/// travels as `ExecState::Failed { cause }` and lands on `attempts.failure_detail`.
///
/// The message is where the *answer* lives — `Unschedulable` alone says nothing,
/// `0/3 nodes are available: 3 Insufficient cpu` says everything — so it is kept
/// whole rather than summarised, only bounded. Bounding matters: a scheduler
/// message enumerating every node of a large cluster is unbounded in principle,
/// and this string is persisted in Postgres and served on the API.
fn render_cause(reason: &str, message: Option<&str>) -> String {
    match message.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => format!("{reason}: {}", truncate_message(m)),
        None => reason.to_string(),
    }
}

/// Longest backend message kept verbatim. Generous enough for a real
/// `FailedScheduling` verdict across a double-digit node count, short enough
/// that a pathological one cannot bloat the event log or the attempt row.
const MAX_MESSAGE_BYTES: usize = 1024;

fn truncate_message(m: &str) -> String {
    if m.len() <= MAX_MESSAGE_BYTES {
        return m.to_string();
    }
    // Cut on a char boundary, never mid-codepoint.
    let mut end = MAX_MESSAGE_BYTES;
    while end > 0 && !m.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… (truncated)", &m[..end])
}

fn container_exit_code(pod: &Pod) -> Option<i32> {
    // The step's exit code — explicitly the `step` container, never the egress
    // sidecar (ADR-0042). The sidecar is a native sidecar (initContainer), so it
    // is not in `container_statuses`, but selecting by name keeps this correct
    // regardless of ordering or future containers.
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .find(|c| c.name == STEP_CONTAINER)
        .or_else(|| {
            pod.status
                .as_ref()
                .unwrap()
                .container_statuses
                .as_ref()
                .unwrap()
                .first()
        })?
        .state
        .as_ref()?
        .terminated
        .as_ref()
        .map(|t| t.exit_code)
}

/// Lowercase, DNS-1123-label-safe slug: `[a-z0-9-]`, collapsed dashes, trimmed.
fn sanitize_dns(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_dash = false;
    for c in s.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// A label *value*: like a DNS slug but bounded to 63 chars.
fn sanitize_label(s: &str) -> String {
    truncate(&sanitize_dns(s), 63)
}

fn truncate(s: &str, max: usize) -> String {
    s.chars()
        .take(max)
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

/// FNV-1a 32-bit — a tiny, fully deterministic hash (no `std` RNG variance), so
/// Pod names are stable across builds and restarts.
fn fnv1a(s: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in s.bytes() {
        hash ^= b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    /// git-bug 1dee2f3: a Pod waiting for a node has no `nodeName`; the log
    /// tail waits for one before it opens the stream.
    #[test]
    fn a_pod_has_a_node_only_once_it_is_scheduled() {
        let mut pod = Pod::default();
        assert!(!has_node(&pod), "no spec");
        pod.spec = Some(k8s_openapi::api::core::v1::PodSpec::default());
        assert!(!has_node(&pod), "not scheduled");
        pod.spec.as_mut().unwrap().node_name = Some(String::new());
        assert!(!has_node(&pod), "empty node name");
        pod.spec.as_mut().unwrap().node_name = Some("ip-10-150-161-100".into());
        assert!(has_node(&pod));
    }
    use scarab_engine::{Attempt, AttemptId, AttemptOutcome, RunId, StepId, StepStatus, Timestamp};

    fn step_with_attempt(run: &str, step: &str, attempt: &str) -> StepRun {
        StepRun {
            key: None,
            run: RunId(run.into()),
            step: StepId(step.into()),
            status: StepStatus::Running,
            attempts: vec![Attempt {
                id: AttemptId(attempt.into()),
                started_at: Timestamp(0),
                failure: None,
                failure_detail: None,
                outcome: AttemptOutcome::Running,
            }],
            needs: vec![],
            gate_kind: None,
        }
    }

    fn busybox() -> StepSpec {
        StepSpec {
            image: "busybox:latest".into(),
            command: vec!["echo".into(), "hi".into()],
            env: vec![("FOO".into(), "bar".into())],
            secrets: vec![],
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
            oidc_token: None,
            resolved_secrets: Default::default(),
            services: vec![],
            uses: vec![],
            matrix_values: Default::default(),
            scope: None,
        }
    }

    fn profile(name: &str, k8s: serde_json::Value) -> scarab_pipeline::PlacementProfile {
        scarab_pipeline::PlacementProfile {
            name: name.into(),
            default: false,
            k8s: Some(k8s),
            registry_auth_only: false,
        }
    }

    fn pod_for(spec: &StepSpec) -> Pod {
        let step = step_with_attempt("run-1", "s", "a1");
        build_pod(
            "scarab-x",
            "ns",
            &step,
            spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        )
    }

    /// A registry with `ecr-push`, a profile that carries a registry
    /// credential (a ServiceAccount with a push role), marked
    /// `registry_auth_only`.
    fn with_push_profile() -> PlacementConfig {
        let mut push = profile(
            "ecr-push",
            serde_json::json!({"spec": {"serviceAccountName": "ecr-pusher"}}),
        );
        push.registry_auth_only = true;
        PlacementConfig {
            profiles: vec![push],
            ..Default::default()
        }
    }

    fn service_account(pod: Pod) -> Option<String> {
        pod.spec.unwrap().service_account_name
    }

    // Attack: an author names the operator's push-credential profile on a Step that runs repository code: a plain run Step, or (through an invoke's list form, or a map aimed at `image`) the build library's sandboxed build Step, where a Dockerfile RUN shares buildkitd's PID namespace. Safe outcome: the launch fails naming the profile and the Step; the profile is never merged.
    #[test]
    fn a_registry_auth_only_profile_fails_a_step_without_registry_auth() {
        let placement = with_push_profile();
        let mut run = busybox();
        run.placement_profiles = vec!["ecr-push".into()];
        let mut sandboxed = run.clone();
        sandboxed.sandbox = Some(sandbox_config());
        for (id, spec) in [("steal", &run), ("image/image", &sandboxed)] {
            let err = apply_placement(pod_for(spec), id, spec, &placement)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("`ecr-push`")
                    && err.contains(&format!("step `{id}`"))
                    && err.contains("registry_auth"),
                "{err}"
            );
        }
    }

    /// A `registry_auth` Step gets the marked profile only when the launch
    /// found it eligible for a credential. A fork pull request's push Step (and a
    /// locked-out Run's, and one from the Pipeline file or an untrusted
    /// library) runs without the profile and does not fail, so its build
    /// stays green and pushes nothing; a trusted push Step gets it.
    #[test]
    fn a_registry_auth_only_profile_applies_only_to_an_eligible_push_step() {
        let placement = with_push_profile();
        let mut push = busybox();
        push.placement_profiles = vec!["ecr-push".into()];
        push.registry_auth = Some(scarab_engine::RegistryAuthConfig {
            owner: "acme".into(),
            name: "web".into(),
            locked_out: true,
            ..Default::default()
        });
        let pod = apply_placement(pod_for(&push), "image/push", &push, &placement)
            .expect("a fork's push Step launches");
        assert_eq!(service_account(pod), None, "the profile is left out");

        let auth = push.registry_auth.as_mut().unwrap();
        auth.locked_out = false;
        auth.library = Some("ab".repeat(32));
        auth.credential_eligible = true;
        let pod = apply_placement(pod_for(&push), "image/push", &push, &placement).unwrap();
        assert_eq!(service_account(pod).as_deref(), Some("ecr-pusher"));
    }

    // Attack: a `registry_auth` Step that reached the executor with sidecar services (the compiler refuses the pair) names the push-credential profile, so `service-N` would run under its ServiceAccount, and an IRSA skip list names no `service-N` (git-bug d2a8efc). Safe outcome: the launch fails naming the profile and the Step; the profile is never merged.
    #[test]
    fn a_registry_auth_only_profile_fails_a_push_step_with_services() {
        let placement = with_push_profile();
        let mut push = busybox();
        push.placement_profiles = vec!["ecr-push".into()];
        push.registry_auth = Some(scarab_engine::RegistryAuthConfig {
            owner: "acme".into(),
            name: "web".into(),
            library: Some("ab".repeat(32)),
            credential_eligible: true,
            ..Default::default()
        });
        push.services = vec![scarab_pipeline::ServiceSpec {
            image: "postgres:16".into(),
            ..Default::default()
        }];
        let err = apply_placement(pod_for(&push), "image/push", &push, &placement)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("`ecr-push`")
                && err.contains("step `image/push`")
                && err.contains("services"),
            "{err}"
        );
    }

    // Attack: a fork pull request's Pipeline (read at the PR head) adds its own Step that names the push-credential profile, with and without `registry_auth: true`, as Run creation stores it. Safe outcome: without `registry_auth` the launch fails; with it, the launch decorator resolves no credential for a Pipeline-file Step, so the profile is left out and the Step never runs with the ServiceAccount.
    #[test]
    fn a_fork_authors_step_never_gets_a_registry_auth_only_profile() {
        let placement = with_push_profile();
        let ir = scarab_pipeline::compile_yaml(
            "steps:\n  - { id: steal, image: alpine, command: [cat, /var/run/secrets/eks.amazonaws.com/serviceaccount/token], placement_profiles: [ecr-push] }\n  - { id: steal2, image: alpine, command: [cat], registry_auth: true, placement_profiles: [ecr-push] }\n",
        )
        .unwrap();
        let stored = |id: &str| {
            let s = ir.steps.iter().find(|s| s.id == id).unwrap();
            let mut spec = busybox();
            spec.placement_profiles = s.placement_profiles.compiled().unwrap().to_vec();
            // As Run creation stores it for a fork, and the launch decorator
            // passes it on: locked out, no library, not eligible.
            spec.registry_auth = s.registry_auth.then(|| scarab_engine::RegistryAuthConfig {
                owner: "acme".into(),
                name: "web".into(),
                locked_out: true,
                ..Default::default()
            });
            spec
        };
        let steal = stored("steal");
        assert!(apply_placement(pod_for(&steal), "steal", &steal, &placement).is_err());
        let steal2 = stored("steal2");
        let pod = apply_placement(pod_for(&steal2), "steal2", &steal2, &placement).unwrap();
        assert_eq!(service_account(pod), None);
    }

    /// default_resources with one axis leaves a step container without a
    /// field a require-resource-limits policy checks (git-bug 9cfeac4).
    #[test]
    fn default_resources_with_one_axis_warns_and_names_the_missing_fields() {
        let with = |cpu_millis, memory_mib| PlacementConfig {
            default_resources: scarab_pipeline::Resources {
                cpu_millis,
                memory_mib,
            },
            ..Default::default()
        };
        let cpu_only = with(Some(500), None).warnings();
        assert_eq!(cpu_only.len(), 1);
        assert!(
            cpu_only[0].contains("not memory_mib")
                && cpu_only[0].contains("requests.memory and limits.memory")
                && cpu_only[0].contains("Kyverno"),
            "{}",
            cpu_only[0]
        );
        let memory_only = with(None, Some(1024)).warnings();
        assert_eq!(memory_only.len(), 1);
        assert!(
            memory_only[0].contains("not cpu_millis") && memory_only[0].contains("requests.cpu"),
            "{}",
            memory_only[0]
        );
        assert!(with(Some(500), Some(1024)).warnings().is_empty());
        assert!(with(None, None).warnings().is_empty());
    }

    /// A profile that carries a registry credential cannot be the default:
    /// the server refuses the config when it loads it.
    #[test]
    fn a_default_registry_auth_only_profile_is_refused() {
        let mut placement = with_push_profile();
        assert_eq!(placement.validate(), Ok(()));
        placement.profiles[0].default = true;
        assert!(placement
            .validate()
            .unwrap_err()
            .contains("`ecr-push` sets both `default` and `registry_auth_only`"));
        // In the operator's file the marker is a plain key, `false` when absent.
        let parsed: PlacementConfig = serde_json::from_value(serde_json::json!({
            "profiles": [
                { "name": "ecr-push", "registry_auth_only": true,
                  "k8s": { "spec": { "serviceAccountName": "x" } } },
                { "name": "big" }
            ]
        }))
        .unwrap();
        assert!(parsed.profiles[0].registry_auth_only);
        assert!(!parsed.profiles[1].registry_auth_only);
    }

    /// The "Pushing images to Amazon ECR" docs page, read whole: the tests
    /// below prove the page's own `ecr-push` profile (git-bug ace8135).
    const ECR_PAGE: &str =
        include_str!("../../../ui/scarab-docs-ui/src/content/docs/usage/pushing-to-ecr.mdx");

    /// The page's chart values (the one `yaml` block whose top-level
    /// `scarab:` key holds the `ecr-push` profile), with `scarab.placement` parsed as the server parses
    /// `SCARAB_PLACEMENT_CONFIG_FILE`: the chart renders that key into the
    /// file verbatim.
    fn ecr_page_placement() -> PlacementConfig {
        let mut values = Vec::new();
        let mut block: Option<String> = None;
        for line in ECR_PAGE.lines() {
            match (&mut block, line.trim_start()) {
                (None, "```yaml") => block = Some(String::new()),
                (Some(_), "```") => values.push(block.take().unwrap()),
                (Some(b), _) => {
                    b.push_str(line);
                    b.push('\n');
                }
                (None, _) => {}
            }
        }
        let chart: Vec<serde_yaml::Value> = values
            .iter()
            .map(|b| serde_yaml::from_str::<serde_yaml::Value>(b).unwrap())
            .filter(|v| {
                v["scarab"]["placement"]["profiles"]
                    .as_sequence()
                    .is_some_and(|ps| ps.iter().any(|p| p["name"] == "ecr-push"))
            })
            .collect();
        assert_eq!(
            chart.len(),
            1,
            "one chart-values block holds the ecr-push profile"
        );
        let placement: PlacementConfig =
            serde_yaml::from_value(chart[0]["scarab"]["placement"].clone())
                .expect("the page's placement values parse as the server's config");
        assert_eq!(placement.validate(), Ok(()));
        placement
    }

    /// The build library's push Step as the page sets it up: it needs the
    /// build Step's workspace, runs as uid 1000, asks for `registry_auth`, names
    /// `ecr-push`, and its launch found it eligible with no credential
    /// resolved (no `REGISTRY_AUTH` secret, no forge trust).
    fn ecr_push_step() -> StepSpec {
        let mut spec = full_spec();
        spec.run_as_user = Some(1000);
        spec.placement_profiles = vec!["ecr-push".into()];
        spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
            owner: "acme".into(),
            name: "web".into(),
            library: Some("ab".repeat(32)),
            credential_eligible: true,
            ..Default::default()
        });
        spec
    }

    /// git-bug ace8135: the page's `ecr-push` profile is marked
    /// `registry_auth_only`, passes the placement guards on an eligible push
    /// Step's Pod, and gives it the ServiceAccount, the login init container
    /// after Scarab's own (as uid 1000, the push Step's uid), the memory volume,
    /// the read-only mount and `DOCKER_CONFIG` on the step container, and an
    /// IRSA skip annotation naming every container Scarab built, while
    /// Scarab's containers, volumes and the step container's own wiring are
    /// as built.
    #[test]
    fn the_ecr_push_profile_from_the_docs_applies_to_an_eligible_push_step() {
        let placement = ecr_page_placement();
        let profile = placement.profile("ecr-push").expect("the page's profile");
        assert!(profile.registry_auth_only && !profile.default);

        let spec = ecr_push_step();
        let built = full_pod_for(&spec);
        let before = built.spec.clone().unwrap();
        let after_pod = apply_placement(built.clone(), "image/push", &spec, &placement)
            .expect("the docs page's profile passes the placement guards");
        let after = after_pod.spec.clone().unwrap();

        assert_eq!(
            after.service_account_name.as_deref(),
            Some("scarab-ecr-push")
        );
        assert_eq!(after.automount_service_account_token, Some(false));

        // `ecr-login` runs after every init container Scarab added, and
        // each of those is unchanged.
        let mut want_inits = init_names(&before);
        for ours in [
            RESULTS_EGRESS_CONTAINER,
            WORKSPACE_INIT_CONTAINER,
            WORKSPACE_EGRESS_CONTAINER,
        ] {
            assert!(want_inits.contains(&ours.to_string()), "{want_inits:?}");
        }
        want_inits.push("ecr-login".into());
        assert_eq!(init_names(&after), want_inits);
        let inits_after = after.init_containers.as_ref().unwrap();
        for c in before.init_containers.as_ref().unwrap() {
            assert_eq!(
                inits_after.iter().find(|a| a.name == c.name),
                Some(c),
                "Scarab's init container `{}` changed",
                c.name
            );
        }
        let login = inits_after.last().unwrap();
        assert_eq!(login.name, "ecr-login");
        let mounts = login.volume_mounts.as_ref().unwrap();
        assert_eq!(mounts.len(), 1, "the login mounts only its own volume");
        assert_eq!(mounts[0].mount_path, "/ecr-login");
        let login_sc = login.security_context.as_ref().unwrap();
        let (b, a) = (step_container(&before), step_container(&after));
        assert_eq!(
            login_sc.run_as_user,
            b.security_context.as_ref().unwrap().run_as_user,
            "the login writes its 0600 file as the push Step's uid"
        );
        assert_eq!(login_sc.run_as_user, Some(1000));
        assert_eq!(login_sc.run_as_non_root, Some(true));
        assert_eq!(
            login_sc.capabilities.as_ref().unwrap().drop,
            Some(vec!["ALL".to_string()])
        );

        // Scarab's volumes are as built; the memory-backed volume is added.
        let vols_after = after.volumes.as_ref().unwrap();
        for v in before.volumes.as_ref().unwrap() {
            assert!(
                vols_after.contains(v),
                "Scarab's volume `{}` changed",
                v.name
            );
        }
        let ecr = vols_after.iter().find(|v| v.name == "ecr-login").unwrap();
        assert_eq!(
            ecr.empty_dir.as_ref().unwrap().medium.as_deref(),
            Some("Memory")
        );

        // The step container keeps its image, command, security context and
        // every built env and mount; the profile adds the mount and
        // DOCKER_CONFIG, and Scarab mounted no registry credential.
        assert_eq!(a.image, b.image);
        assert_eq!(a.command, b.command);
        assert_eq!(a.security_context, b.security_context);
        let env_after = a.env.as_ref().unwrap();
        for e in b.env.as_ref().unwrap() {
            assert!(env_after.contains(e), "built env `{}` changed", e.name);
        }
        assert!(b
            .env
            .as_ref()
            .unwrap()
            .iter()
            .all(|e| e.name != "DOCKER_CONFIG"));
        assert_eq!(
            env_after
                .iter()
                .find(|e| e.name == "DOCKER_CONFIG")
                .and_then(|e| e.value.as_deref()),
            Some("/ecr-login")
        );
        let mut want_mounts = b.volume_mounts.clone().unwrap();
        assert!(want_mounts
            .iter()
            .all(|m| m.mount_path != REGISTRY_AUTH_MOUNT_PATH));
        want_mounts.push(VolumeMount {
            name: "ecr-login".into(),
            mount_path: "/ecr-login".into(),
            read_only: Some(true),
            ..Default::default()
        });
        assert_eq!(a.volume_mounts.as_ref(), Some(&want_mounts));
        assert_eq!(after.containers.len(), 1);

        // The IRSA skip annotation names every container Scarab built, so
        // only `ecr-login` gets the role; Scarab's own annotations are kept.
        let ann_before = built.metadata.annotations.clone().unwrap_or_default();
        let ann_after = after_pod.metadata.annotations.clone().unwrap();
        for (k, v) in &ann_before {
            assert_eq!(ann_after.get(k), Some(v), "annotation `{k}` changed");
        }
        let skipped: Vec<&str> = ann_after
            .get("eks.amazonaws.com/skip-containers")
            .expect("the skip annotation")
            .split(',')
            .collect();
        let mut built_names = init_names(&before);
        built_names.extend(before.containers.iter().map(|c| c.name.clone()));
        for name in &built_names {
            assert!(skipped.contains(&name.as_str()), "`{name}` gets the role");
        }
        assert!(!skipped.contains(&"ecr-login"));
        // The page's table lists the same containers.
        for name in &built_names {
            assert!(ECR_PAGE.contains(&format!("| `{name}` |")), "{name}");
        }
    }

    /// The page's warning: where the launch resolved a registry credential
    /// for the push Step (a `REGISTRY_AUTH` secret, or the forge-derived
    /// one), Scarab sets `DOCKER_CONFIG` itself, and the `ecr-push` profile
    /// is refused at launch, naming the variable and the profile.
    #[test]
    fn the_ecr_push_profile_from_the_docs_is_refused_where_scarab_mounts_a_registry_credential() {
        let placement = ecr_page_placement();
        for derived in [false, true] {
            let mut spec = ecr_push_step();
            let auth = spec.registry_auth.as_mut().unwrap();
            if derived {
                auth.derived_auth = Some(scarab_engine::RegistryCredential {
                    registry: "ghcr.io".into(),
                    username: "x-access-token".into(),
                    token: "t".into(),
                });
            } else {
                auth.registry_auth_json = Some(r#"{"auths":{}}"#.into());
            }
            let err = apply_placement(full_pod_for(&spec), "image/push", &spec, &placement)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("placement_profile `ecr-push`") && err.contains("`DOCKER_CONFIG`"),
                "{derived}: {err}"
            );
        }
    }

    // Attack: an author names the page's `ecr-push` profile on the build library's sandboxed build Step (a Dockerfile RUN shares buildkitd's PID namespace), or on a fork's push Step. Safe outcome: the build Step's launch fails naming the profile; on the fork's push Step the profile is left out, so the Pod never runs as the push ServiceAccount.
    #[test]
    fn the_ecr_push_profile_from_the_docs_never_reaches_the_build_step_or_a_fork() {
        let placement = ecr_page_placement();
        let mut build = full_spec();
        build.sandbox = Some(sandbox_config());
        build.placement_profiles = vec!["ecr-push".into()];
        let err = apply_placement(full_pod_for(&build), "image/image", &build, &placement)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("`ecr-push`") && err.contains("step `image/image`"),
            "{err}"
        );

        let mut fork = ecr_push_step();
        let auth = fork.registry_auth.as_mut().unwrap();
        auth.locked_out = true;
        auth.credential_eligible = false;
        let pod = apply_placement(full_pod_for(&fork), "image/push", &fork, &placement).unwrap();
        let ps = pod.spec.unwrap();
        assert_eq!(ps.service_account_name, None);
        assert!(!init_names(&ps).contains(&"ecr-login".to_string()));
    }

    /// The marker holds when the marked profile is named after an unmarked
    /// one on a run Step, when it is named twice, and on a push Step whose
    /// library trust was revoked after Run creation (the stored library hash
    /// is still there; the launch found the Step not eligible).
    #[test]
    fn the_marker_holds_for_a_second_profile_and_a_revoked_trust() {
        let mut placement = ecr_page_placement();
        placement.profiles.push(profile(
            "plain",
            serde_json::json!({"spec": {"nodeSelector": {"pool": "x"}}}),
        ));
        for names in [vec!["plain", "ecr-push"], vec!["ecr-push", "ecr-push"]] {
            let mut run = full_spec();
            run.placement_profiles = names.iter().map(|n| n.to_string()).collect();
            assert!(apply_placement(full_pod_for(&run), "steal", &run, &placement).is_err());
        }
        let mut revoked = ecr_push_step();
        revoked.placement_profiles = vec!["plain".into(), "ecr-push".into()];
        revoked.registry_auth.as_mut().unwrap().credential_eligible = false;
        let pod =
            apply_placement(full_pod_for(&revoked), "image/push", &revoked, &placement).unwrap();
        let ps = pod.spec.unwrap();
        assert_eq!(ps.service_account_name, None);
        assert!(!init_names(&ps).contains(&"ecr-login".to_string()));
    }

    #[test]
    fn placement_baseline_is_stamped_on_every_pod() {
        let spec = busybox(); // no placement fields at all
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({
                "spec": { "tolerations": [
                    {"key":"workload-type","operator":"Equal","value":"application-sub-critical","effect":"NoSchedule"}
                ]}
            })),
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let tol = &ps.tolerations.unwrap()[0];
        assert_eq!(tol.key.as_deref(), Some("workload-type"));
        assert_eq!(tol.value.as_deref(), Some("application-sub-critical"));
    }

    #[test]
    fn placement_profiles_merge_in_listed_order() {
        let mut spec = busybox();
        spec.placement_profiles = vec!["arm64".into(), "critical".into()];
        let placement = PlacementConfig {
            profiles: vec![
                profile(
                    "arm64",
                    serde_json::json!({"spec":{"nodeSelector":{"kubernetes.io/arch":"arm64"}}}),
                ),
                profile(
                    "critical",
                    serde_json::json!({"spec":{"tolerations":[
                    {"key":"workload-type","operator":"Equal","value":"application-critical","effect":"NoSchedule"}]}}),
                ),
            ],
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        assert_eq!(
            ps.node_selector
                .unwrap()
                .get("kubernetes.io/arch")
                .map(String::as_str),
            Some("arm64")
        );
        assert_eq!(
            ps.tolerations.unwrap()[0].value.as_deref(),
            Some("application-critical")
        );
    }

    #[test]
    fn placement_resources_go_on_step_container_as_guaranteed_qos() {
        let mut spec = busybox();
        spec.resources = scarab_pipeline::Resources {
            cpu_millis: Some(8000),
            memory_mib: Some(16384),
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap()
            .spec
            .unwrap();
        let c = ps
            .containers
            .into_iter()
            .find(|c| c.name == STEP_CONTAINER)
            .unwrap();
        let r = c.resources.unwrap();
        assert_eq!(r.requests.as_ref().unwrap()["cpu"].0, "8000m");
        assert_eq!(r.limits.as_ref().unwrap()["memory"].0, "16384Mi");
    }

    #[test]
    fn placement_default_resources_used_when_step_requests_none() {
        let spec = busybox();
        let placement = PlacementConfig {
            default_resources: scarab_pipeline::Resources {
                cpu_millis: Some(1000),
                memory_mib: Some(2048),
            },
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let c = ps
            .containers
            .into_iter()
            .find(|c| c.name == STEP_CONTAINER)
            .unwrap();
        assert_eq!(c.resources.unwrap().requests.unwrap()["cpu"].0, "1000m");
    }

    #[test]
    fn unknown_placement_profile_is_fail_closed() {
        let mut spec = busybox();
        spec.placement_profiles = vec!["ghost".into()];
        // A registry that holds a profile, so a refusal that listed it would show.
        let err = apply_placement(pod_for(&spec), "s", &spec, &with_push_profile())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("placement profile `ghost`")
                && err.contains("not in the operator's placement config")
                && !err.contains("ecr-push"),
            "got: {err}"
        );
    }

    // RT-R2-2: the profile names a Step gives come from the Pipeline file,
    // so Run creation checks them against the registry the executor reads.
    // An unknown name is refused naming the step and the name, and no other
    // profile (git-bug 387f0a3: a repo author must not be able to list the
    // operator's profiles by naming a bogus one); a `registry_auth_only`
    // profile on a Step without `registry_auth` with the text the launch uses.
    #[test]
    fn profile_refusals_name_the_step_and_the_profile_and_no_other_profile() {
        let mut placement = with_push_profile();
        placement
            .profiles
            .push(profile("big", serde_json::json!({"spec":{}})));
        let refused = placement.profile_refusals("build", &["bgi".into()], false);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(
            refused[0].contains("step `build`")
                && refused[0].contains("`bgi`")
                && !refused[0].contains("`big`")
                && !refused[0].contains("ecr-push"),
            "{refused:?}"
        );
        let refused = placement.profile_refusals("steal", &["ecr-push".into()], false);
        assert_eq!(
            refused,
            vec![registry_auth_only_refusal("steal", "ecr-push")]
        );
        assert!(placement
            .profile_refusals("image/push", &["ecr-push".into(), "big".into()], true)
            .is_empty());
    }

    // RT-R2-2: a `registry_auth_only` profile named on a Step without
    // `registry_auth` is the Step's as its author wrote it; no retry changes
    // it. The launch fails the step (`Refused`), not a launch error the
    // scheduler retries until the Run dead-letters.
    #[test]
    fn a_registry_auth_only_profile_on_a_step_without_registry_auth_fails_the_step() {
        let placement = with_push_profile();
        let mut run = busybox();
        run.placement_profiles = vec!["ecr-push".into()];
        let err = apply_placement(pod_for(&run), "steal", &run, &placement).unwrap_err();
        assert!(err.authored, "{err}");
        assert!(matches!(err.into_exec_error(), ExecError::Refused(m) if m.contains("`ecr-push`")),);
    }

    // The API server's text for a Pod Security denial (the pod-security
    // admission plugin's `violates PodSecurity %q: %s`, prefixed with the
    // Forbidden status's `pods "<name>" is forbidden: `).
    const POD_SECURITY_DENIAL: &str = "pods \"x\" is forbidden: violates PodSecurity \
        \"restricted:latest\": allowPrivilegeEscalation != false (container \"step\" must set \
        securityContext.allowPrivilegeEscalation=false)";
    // The LimitRanger admission plugin's text for a limit above the range's max.
    const LIMIT_RANGE_DENIAL: &str =
        "pods \"x\" is forbidden: maximum cpu usage per Container is 1, but limit is 2";
    // The ResourceQuota admission plugin's text.
    const QUOTA_DENIAL: &str = "pods \"x\" is forbidden: exceeded quota: steps, requested: pods=1";

    // RT-R2-1, git-bug 54b98bf: an overlay that keeps to the author's fields
    // can make a Pod the API server refuses. A 400 or 422, or a 403 from Pod
    // Security or a LimitRange, for a Pod that passes a dry run without the
    // overlay fails the step with the API's reason. A dry run that fails too
    // (an invalid operator baseline, an RBAC denial), a step with no overlay
    // (not asked), a quota denial (a retry passes once other Pods finish) and
    // a 500 stay launch errors.
    #[test]
    fn a_pod_kubernetes_refuses_fails_the_step_only_when_the_overlay_is_the_cause() {
        let invalid =
            "Pod \"x\" is invalid: spec.nodeSelector: Invalid value: \"not a label value!\"";
        for (code, message) in [
            (400, invalid),
            (422, invalid),
            (403, POD_SECURITY_DENIAL),
            (403, LIMIT_RANGE_DENIAL),
        ] {
            let again = denied(code, message);
            match overlay_refusal(code, message, Some(&again), Some(true)) {
                Some(ExecError::Refused(m)) => {
                    assert!(m.contains("k8s_overlay") && m.contains(message), "{m}")
                }
                other => panic!("{code} {message}: {other:?}"),
            }
            assert!(overlay_refusal(code, message, Some(&again), Some(false)).is_none());
            assert!(overlay_refusal(code, message, Some(&again), None).is_none());
            assert!(overlay_refusal(code, message, None, Some(true)).is_none());
        }
        let quota = denied(403, QUOTA_DENIAL);
        assert!(overlay_refusal(403, QUOTA_DENIAL, Some(&quota), Some(true)).is_none());
        assert!(overlay_refusal(500, "etcd", Some(&denied(500, "etcd")), Some(true)).is_none());
    }

    fn denied(code: u16, message: &str) -> DryRun {
        DryRun::Denied {
            code,
            message: message.into(),
        }
    }

    // M1 / RT-14: a 403 for a step with a `k8s_overlay` is the overlay's
    // fault only when the same Pod is denied again by a dry run and the
    // Pod without the overlay passes. A denial gone by the dry run (a
    // ServiceAccount created a moment later, a webhook that answers per
    // call) stays a launch error; a policy's text that holds the words
    // "exceeded quota" is not the ResourceQuota plugin's shape and fails the
    // step; the plugin's own shape is denied twice (it evaluates dry runs)
    // and stays a launch error; RBAC fails both dry runs.
    #[test]
    fn a_403_is_the_overlays_only_when_a_dry_run_denies_it_again() {
        let budget = "admission webhook \"budget.example.com\" denied the request: team GPU \
            budget in use, retry when a Pod finishes";
        let no_sa = "pods \"x\" is forbidden: error looking up service account \
            ci-steps/deployer: serviceaccount \"deployer\" not found";
        for transient in [budget, no_sa] {
            assert!(
                overlay_refusal(403, transient, Some(&DryRun::Passes), Some(true)).is_none(),
                "{transient}"
            );
            assert!(overlay_refusal(403, transient, Some(&DryRun::Failed), Some(true)).is_none());
        }
        let kyverno = "admission webhook \"validate.kyverno.svc-fail\" denied the request: \
            policy Pod/ci-steps/x: gpu-limit: this team exceeded quota of 1 GPU per Pod";
        let vap = "pods \"x\" is forbidden: ValidatingAdmissionPolicy 'max-gpu' with binding \
            'b' denied request: step exceeded quota for nvidia.com/gpu (max 1)";
        for policy in [kyverno, vap] {
            match overlay_refusal(403, policy, Some(&denied(403, policy)), Some(true)) {
                Some(ExecError::Refused(m)) => assert!(m.contains(policy), "{m}"),
                other => panic!("{policy}: {other:?}"),
            }
        }
        // Denied again, but by the quota this time: a launch error.
        assert!(
            overlay_refusal(403, kyverno, Some(&denied(403, QUOTA_DENIAL)), Some(true)).is_none()
        );
        let rbac = "pods is forbidden: User \"system:serviceaccount:scarab:scarab\" cannot \
            create resource \"pods\" in API group \"\" in the namespace \"ci-steps\"";
        assert!(overlay_refusal(403, rbac, Some(&denied(403, rbac)), Some(false)).is_none());
    }

    /// A `Status` body from `tests/fixtures/denials` (see its README).
    fn recorded_denial(file: &str) -> kube::core::Status {
        let path = format!(
            "{}/tests/fixtures/denials/{file}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let body = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    // git-bug 1d983fd: the denials Kubernetes' built-in admission answers a
    // Pod create and a dry-run create with, as `just test record-denials`
    // records them. Each is classified with the Pod without the overlay
    // passing: a ValidatingAdmissionPolicy (403 or 422), a LimitRange and
    // Pod Security fail the step with the dry run's message; a ResourceQuota
    // stays a launch error the scheduler retries. None is the chart's step
    // Pod policy.
    #[test]
    fn recorded_builtin_denials_are_classified() {
        for (case, code, the_overlays) in [
            ("vap_forbidden", 403, true),
            ("vap_invalid", 422, true),
            ("limit_range", 403, true),
            ("pod_security", 403, true),
            ("resource_quota", 403, false),
        ] {
            let create = recorded_denial(case);
            let dry_run = recorded_denial(&format!("{case}.dry_run"));
            assert_eq!((create.code, dry_run.code), (code, code), "{case}");
            let got = overlay_refusal(
                create.code,
                &create.message,
                Some(&denied(dry_run.code, &dry_run.message)),
                Some(true),
            );
            match (the_overlays, got) {
                (true, Some(ExecError::Refused(m))) => {
                    assert!(m.contains(&dry_run.message), "{case}: {m}")
                }
                (false, None) => {}
                (_, got) => panic!("{case}: {got:?}"),
            }
            let e = kube::Error::Api(create.boxed());
            assert!(admission_policy_refusal(&e).is_none(), "{case}");
        }
    }

    // m8: the API server's message reaches the Run's author; both failures
    // copy at most 1,024 bytes of it, cut on a char boundary and marked
    // with `…` where it was cut.
    #[test]
    fn the_copied_admission_message_is_capped_at_1024_bytes() {
        // 1,023 ASCII bytes, then a 3-byte char across the 1,024th byte.
        let long = format!("{}€{}", "a".repeat(1023), "b".repeat(4000));
        let copied = |m: String, prefix: &str| m.strip_prefix(prefix).unwrap().to_string();
        let Some(ExecError::Refused(m)) =
            overlay_refusal(422, &long, Some(&denied(422, &long)), Some(true))
        else {
            panic!("refused");
        };
        let m = copied(m, "the step's k8s_overlay makes a Pod Kubernetes refuses: ");
        assert_eq!(m, format!("{}…", "a".repeat(1023)));
        let policy = format!(
            "pods \"x\" is forbidden: ValidatingAdmissionPolicy 'scarab-step-pods.ci' {}",
            "é".repeat(2000)
        );
        let e = kube::Error::Api(
            kube::core::Status::failure(&policy, "Forbidden")
                .with_code(403)
                .boxed(),
        );
        let Some(ExecError::Refused(m)) = admission_policy_refusal(&e) else {
            panic!("refused");
        };
        let m = copied(
            m,
            "the cluster's step Pod admission policy refused the step Pod: ",
        );
        let kept = m.strip_suffix('…').expect("the cut is marked");
        assert!(kept.len() <= 1024 && kept.len() > 1020, "{}", kept.len());
        assert!(policy.starts_with(kept));
        // A short message is copied whole.
        assert_eq!(capped_admission_message("short"), "short");
    }

    /// `launch` against a fake API server that has no Pod and answers the
    /// Pod create with `code` and `message`, as Kubernetes does: a `Status`.
    /// Returns the errors of a step launch, a shared-service launch and a
    /// debug Pod launch, in that order.
    async fn launch_refused_with(
        code: u16,
        reason: &'static str,
        message: &'static str,
    ) -> [ExecError; 3] {
        use axum::http::{Method, StatusCode};
        let _ = rustls::crypto::ring::default_provider().install_default();
        let status = |code: u16, reason: &str, message: &str| {
            (
                StatusCode::from_u16(code).unwrap(),
                axum::Json(serde_json::json!({
                    "kind": "Status", "apiVersion": "v1", "metadata": {},
                    "status": "Failure", "message": message, "reason": reason, "code": code,
                })),
            )
        };
        let app = axum::Router::new().fallback(move |method: Method| async move {
            if method == Method::POST {
                status(code, reason, message)
            } else {
                status(404, "NotFound", "pods \"scarab-x\" not found")
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = kube::Config::new(format!("http://{addr}").parse().unwrap());
        let client = kube::Client::try_from(config).unwrap();
        let exec = K8sExecutor::with_client("ci-steps", client);
        let step = step_with_attempt("run-1", "build", "a1");
        let service = scarab_pipeline::ServiceSpec {
            image: "postgres:16".into(),
            ports: vec![5432],
            ..Default::default()
        };
        [
            exec.launch(&step, &busybox()).await.expect_err("step"),
            exec.launch_service(&step.run, 0, "db", &service)
                .await
                .expect_err("service"),
            exec.launch_debug(&step, "busybox:latest", &Default::default(), None, 60)
                .await
                .err()
                .expect("debug"),
        ]
    }

    /// The fake API server's answers to the Pod creates of an overlaid
    /// step: `None` admits the Pod (a 201 with the Pod back), `Some` is a
    /// `Status` with that code and message.
    #[derive(Clone, Copy)]
    struct OverlaidAnswers {
        /// The real create.
        real: (u16, &'static str),
        /// A dry-run create of the Pod with the overlay.
        with_overlay: Option<(u16, &'static str)>,
        /// A dry-run create of the Pod without the overlay.
        without_overlay: Option<(u16, &'static str)>,
    }

    /// `launch` of a step with a `k8s_overlay` (`nodeSelector: {gpu:
    /// a100}`) against a fake API server that has no Pod and answers each
    /// Pod create as `answers` says, telling a dry run (`?dryRun=All`) from
    /// the real create and the overlaid Pod from the one without the
    /// overlay by its body. Returns the error and every create it got:
    /// `(dry run, overlaid)`.
    async fn launch_overlaid_refused_with(
        answers: OverlaidAnswers,
    ) -> (ExecError, Vec<(bool, bool)>) {
        use axum::http::{Method, StatusCode, Uri};
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let _ = rustls::crypto::ring::default_provider().install_default();
        // As the API server answers: the `reason` goes with the code (kube's
        // `get_opt` reads a missing Pod from `reason: NotFound`).
        let status = |code: u16, message: &str| {
            let reason = match code {
                400 => "BadRequest",
                403 => "Forbidden",
                404 => "NotFound",
                422 => "Invalid",
                _ => "InternalError",
            };
            (
                StatusCode::from_u16(code).unwrap(),
                axum::Json(serde_json::json!({
                    "kind": "Status", "apiVersion": "v1", "metadata": {},
                    "status": "Failure", "message": message, "reason": reason,
                    "code": code,
                })),
            )
                .into_response()
        };
        let creates = Arc::new(Mutex::new(Vec::new()));
        let seen = creates.clone();
        let app = axum::Router::new().fallback(
            move |method: Method, uri: Uri, body: axum::body::Bytes| {
                let seen = seen.clone();
                async move {
                    if method != Method::POST {
                        return status(404, "pods \"scarab-x\" not found");
                    }
                    let is_dry_run = uri.query().is_some_and(|q| q.contains("dryRun=All"));
                    let pod: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let overlaid = pod["spec"]["nodeSelector"]["gpu"] == "a100";
                    seen.lock().unwrap().push((is_dry_run, overlaid));
                    let answer = match (is_dry_run, overlaid) {
                        (false, _) => Some(answers.real),
                        (true, true) => answers.with_overlay,
                        (true, false) => answers.without_overlay,
                    };
                    match answer {
                        Some((code, message)) => status(code, message),
                        None => (
                            StatusCode::CREATED,
                            [("content-type", "application/json")],
                            body,
                        )
                            .into_response(),
                    }
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = kube::Config::new(format!("http://{addr}").parse().unwrap());
        let client = kube::Client::try_from(config).unwrap();
        let exec = K8sExecutor::with_client("ci-steps", client);
        let step = step_with_attempt("run-1", "build", "a1");
        let mut spec = busybox();
        spec.k8s_overlay = Some(serde_json::json!({"spec": {"nodeSelector": {"gpu": "a100"}}}));
        let err = exec.launch(&step, &spec).await.expect_err("launch");
        let creates = creates.lock().unwrap().clone();
        (err, creates)
    }

    // git-bug 54b98bf: a 403 from Pod Security for a step Pod whose
    // overlay is the cause failed with a launch error the scheduler retried
    // until the Run dead-lettered. When the same Pod is denied again by a
    // dry run and passes one without its overlay, the step fails with the
    // API's reason. An RBAC denial fails the dry run without the overlay
    // too, and a ResourceQuota denial is not asked about; both stay launch
    // errors.
    #[tokio::test]
    async fn a_403_for_a_pod_that_passes_a_dry_run_without_its_overlay_fails_the_step() {
        let (err, creates) = launch_overlaid_refused_with(OverlaidAnswers {
            real: (403, POD_SECURITY_DENIAL),
            with_overlay: Some((403, POD_SECURITY_DENIAL)),
            without_overlay: None,
        })
        .await;
        match err {
            ExecError::Refused(m) => assert!(m.contains(POD_SECURITY_DENIAL), "{m}"),
            other => panic!("Pod Security: {other:?}"),
        }
        assert_eq!(creates, [(false, true), (true, true), (true, false)]);
        let rbac = "pods is forbidden: User \"system:serviceaccount:scarab:scarab\" cannot \
            create resource \"pods\" in API group \"\" in the namespace \"ci-steps\"";
        let (err, _) = launch_overlaid_refused_with(OverlaidAnswers {
            real: (403, rbac),
            with_overlay: Some((403, rbac)),
            without_overlay: Some((403, rbac)),
        })
        .await;
        assert!(matches!(err, ExecError::Launch(_)), "RBAC: {err:?}");
    }

    // M1 / RT-14: the real create is denied by a webhook or a missing
    // ServiceAccount, and the dry run of the same Pod a moment later
    // passes: the denial was of the moment, so it stays a launch error the
    // scheduler retries (0.7.0's behaviour), and the Pod without the
    // overlay is not asked about.
    #[tokio::test]
    async fn a_403_gone_by_the_dry_run_stays_a_launch_error() {
        for transient in [
            "admission webhook \"budget.example.com\" denied the request: team GPU budget in \
             use, retry when a Pod finishes",
            "pods \"scarab-build-a1-0\" is forbidden: error looking up service account \
             ci-steps/deployer: serviceaccount \"deployer\" not found",
        ] {
            let (err, creates) = launch_overlaid_refused_with(OverlaidAnswers {
                real: (403, transient),
                with_overlay: None,
                without_overlay: None,
            })
            .await;
            assert!(matches!(err, ExecError::Launch(_)), "{transient}: {err:?}");
            assert_eq!(creates, [(false, true), (true, true)], "{transient}");
        }
    }

    // M1 / RT-14: a policy that denies the overlaid Pod on every request
    // fails the step even when its text holds the words "exceeded quota";
    // only the ResourceQuota plugin's shape (`is forbidden: exceeded quota:
    // <name>`), which it gives the dry run too, stays a launch error.
    #[tokio::test]
    async fn only_the_resource_quota_shape_of_exceeded_quota_is_retried() {
        let policy = "admission webhook \"validate.kyverno.svc-fail\" denied the request: \
            policy Pod/ci-steps/x: gpu-limit: this team exceeded quota of 1 GPU per Pod";
        let (err, _) = launch_overlaid_refused_with(OverlaidAnswers {
            real: (403, policy),
            with_overlay: Some((403, policy)),
            without_overlay: None,
        })
        .await;
        match err {
            ExecError::Refused(m) => assert!(m.contains("gpu-limit"), "{m}"),
            other => panic!("policy: {other:?}"),
        }
        let (err, creates) = launch_overlaid_refused_with(OverlaidAnswers {
            real: (403, QUOTA_DENIAL),
            with_overlay: Some((403, QUOTA_DENIAL)),
            without_overlay: None,
        })
        .await;
        assert!(matches!(err, ExecError::Launch(_)), "quota: {err:?}");
        assert_eq!(creates, [(false, true)], "a quota denial asks nothing more");
        // A transient denial whose dry run meets the quota: a launch error.
        let (err, _) = launch_overlaid_refused_with(OverlaidAnswers {
            real: (403, policy),
            with_overlay: Some((403, QUOTA_DENIAL)),
            without_overlay: None,
        })
        .await;
        assert!(
            matches!(err, ExecError::Launch(_)),
            "quota on the dry run: {err:?}"
        );
    }

    // git-bug 07f0de3: the chart's step Pod admission policy denies the
    // Pod create (a step Pod naming another Secret, say). The refusal does
    // not pass on a retry, so the step fails with the API's reason
    // (`Refused`) instead of a launch error the scheduler retries until the
    // Run dead-letters; a shared-service Pod and a debug Pod get the same
    // `Refused`. A 403 from anything else (a quota, RBAC, another policy)
    // stays what it was: a launch error (`Other` for the debug Pod).
    #[tokio::test]
    async fn a_pod_the_step_pod_admission_policy_denies_fails_the_step() {
        let denial = "pods \"scarab-build-a1-0\" is forbidden: ValidatingAdmissionPolicy \
            'scarab-step-pods.ci.scarab' with binding 'scarab-step-pods.ci.scarab' denied \
            request: Scarab step Pod policy: a Secret volume names a Secret that is not the \
            Pod's own";
        for code in [403, 422] {
            for (what, err) in ["step", "service", "debug"]
                .into_iter()
                .zip(launch_refused_with(code, "Forbidden", denial).await)
            {
                match err {
                    ExecError::Refused(m) => {
                        assert!(
                            m.contains("Scarab step Pod policy: a Secret volume"),
                            "{what}: {m}"
                        )
                    }
                    other => panic!("{what} {code}: {other:?}"),
                }
            }
        }
        for (code, message) in [
            (
                403,
                "pods \"x\" is forbidden: exceeded quota: steps, requested: pods=1",
            ),
            (
                403,
                "pods \"x\" is forbidden: ValidatingAdmissionPolicy 'other' with binding \
                 'other' denied request: no",
            ),
            (
                500,
                "ValidatingAdmissionPolicy 'scarab-step-pods.ci.scarab' etcd timeout",
            ),
        ] {
            let [step, service, debug] = launch_refused_with(code, "Forbidden", message).await;
            assert!(
                matches!(step, ExecError::Launch(_)),
                "{code} {message}: {step:?}"
            );
            assert!(
                matches!(service, ExecError::Launch(_)),
                "{code} {message}: {service:?}"
            );
            assert!(
                matches!(debug, ExecError::Other(_)),
                "{code} {message}: {debug:?}"
            );
        }
    }

    #[test]
    fn k8s_overlay_applies_after_the_operator_layers() {
        let mut spec = busybox();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"nodeSelector":{"gpu":"a100"}}}));
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({"spec":{"nodeSelector":{"pool":"ci"}}})),
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let selector = ps.node_selector.unwrap();
        assert_eq!(selector["pool"], "ci");
        assert_eq!(selector["gpu"], "a100");
    }

    // Attack (git-bug 5b6b5cf): the step's overlay rewrites what the
    // operator's baseline set. Safe outcome: refused, naming the field.
    #[test]
    fn k8s_overlay_may_not_override_the_baseline() {
        let mut spec = busybox();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"nodeSelector":{"pool":"mine"}}}));
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({"spec":{"nodeSelector":{"pool":"ci"}}})),
            ..Default::default()
        };
        let err = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`spec.nodeSelector.pool`"), "got: {err}");
        assert!(err.contains("k8s_overlay"), "got: {err}");
    }

    /// The fullest step Pod: the results sidecar, the workspace fetcher and
    /// drain, and the workspace volumes and mounts on the step container.
    fn full_pod_for(spec: &StepSpec) -> Pod {
        let egress = ResultsEgress {
            base_url: "http://scarab-server".into(),
            token_secret: b"secret".to_vec(),
            sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
        };
        let step = step_with_attempt("run-1", "s", "a1");
        build_pod(
            "scarab-x",
            "ns",
            &step,
            spec,
            Some(&egress),
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&sample_fetch()),
        )
    }

    fn full_spec() -> StepSpec {
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-a".into()];
        spec
    }

    fn step_container(ps: &k8s_openapi::api::core::v1::PodSpec) -> &Container {
        ps.containers
            .iter()
            .find(|c| c.name == STEP_CONTAINER)
            .expect("step container")
    }

    fn init_names(ps: &k8s_openapi::api::core::v1::PodSpec) -> Vec<String> {
        ps.init_containers
            .iter()
            .flatten()
            .map(|c| c.name.clone())
            .collect()
    }

    #[test]
    fn profile_tolerations_add_to_the_baseline_and_duplicates_appear_once() {
        let pool = serde_json::json!(
            {"key":"dedicated","operator":"Equal","value":"ci","effect":"NoSchedule"});
        let arm = serde_json::json!(
            {"key":"arch","operator":"Equal","value":"arm64","effect":"NoSchedule"});
        let mut spec = busybox();
        spec.placement_profiles = vec!["arm64".into()];
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({"spec":{"tolerations":[pool.clone()]}})),
            profiles: vec![profile(
                "arm64",
                serde_json::json!({"spec":{"tolerations":[pool, arm]}}),
            )],
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let values: Vec<_> = ps
            .tolerations
            .unwrap()
            .into_iter()
            .map(|t| t.value.unwrap_or_default())
            .collect();
        assert_eq!(values, vec!["ci".to_string(), "arm64".to_string()]);
    }

    #[test]
    fn profile_on_the_step_container_keeps_its_image_command_env_and_mounts() {
        let mut spec = full_spec();
        spec.placement_profiles = vec!["unconfined".into()];
        let placement = PlacementConfig {
            profiles: vec![profile(
                "unconfined",
                serde_json::json!({"spec":{"containers":[
                    {"name":"step","securityContext":{"seccompProfile":{"type":"Unconfined"}}}
                ]}}),
            )],
            ..Default::default()
        };
        let before = full_pod_for(&spec).spec.unwrap();
        let after = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let (b, a) = (step_container(&before), step_container(&after));
        assert_eq!(a.image, b.image);
        assert_eq!(a.command, b.command);
        assert_eq!(a.args, b.args);
        assert_eq!(a.env, b.env);
        assert!(b.volume_mounts.as_ref().is_some_and(|m| !m.is_empty()));
        assert_eq!(a.volume_mounts, b.volume_mounts);
        let sc = a.security_context.as_ref().unwrap();
        assert_eq!(sc.seccomp_profile.as_ref().unwrap().type_, "Unconfined");
        // The rest of the step's hardened context is still there.
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(after.containers.len(), 1);
        assert_eq!(init_names(&after), init_names(&before));
    }

    #[test]
    fn profile_adding_an_init_container_keeps_scarabs_containers_and_volumes() {
        let mut spec = full_spec();
        spec.placement_profiles = vec!["ecr".into()];
        let placement = PlacementConfig {
            profiles: vec![profile(
                "ecr",
                serde_json::json!({"spec":{
                    "initContainers":[{"name":"ecr-login","image":"amazon/aws-cli:2"}],
                    "volumes":[{"name":"ecr-creds","emptyDir":{}}],
                    "containers":[{"name":"step","volumeMounts":[
                        {"name":"ecr-creds","mountPath":"/ecr"}]}]
                }}),
            )],
            ..Default::default()
        };
        let before = full_pod_for(&spec).spec.unwrap();
        let after = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();

        let mut want_inits = init_names(&before);
        assert!(want_inits.contains(&RESULTS_EGRESS_CONTAINER.to_string()));
        assert!(want_inits.contains(&WORKSPACE_INIT_CONTAINER.to_string()));
        assert!(want_inits.contains(&WORKSPACE_EGRESS_CONTAINER.to_string()));
        want_inits.push("ecr-login".into());
        assert_eq!(init_names(&after), want_inits);

        let vol_names = |ps: &k8s_openapi::api::core::v1::PodSpec| -> Vec<String> {
            ps.volumes
                .iter()
                .flatten()
                .map(|v| v.name.clone())
                .collect()
        };
        let mut want_vols = vol_names(&before);
        want_vols.push("ecr-creds".into());
        assert_eq!(vol_names(&after), want_vols);

        let mut want_mounts = step_container(&before).volume_mounts.clone().unwrap();
        want_mounts.push(VolumeMount {
            name: "ecr-creds".into(),
            mount_path: "/ecr".into(),
            ..Default::default()
        });
        assert_eq!(
            step_container(&after).volume_mounts.as_ref(),
            Some(&want_mounts)
        );
    }

    #[test]
    fn layer_env_merges_by_name_on_the_step_container() {
        // The baseline adds a variable to the step; a profile replaces its
        // value by name, and the overlay adds one more. The step's built env
        // is untouched.
        let mut spec = busybox();
        spec.placement_profiles = vec!["proxy".into()];
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"containers":[
            {"name":"step","env":[{"name":"EXTRA","value":"1"}]}
        ]}}));
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({"spec":{"containers":[
                {"name":"step","env":[{"name":"HTTP_PROXY","value":"http://baseline:3128"}]}
            ]}})),
            profiles: vec![profile(
                "proxy",
                serde_json::json!({"spec":{"containers":[
                    {"name":"step","env":[{"name":"HTTP_PROXY","value":"http://overlay:3128"}]}
                ]}}),
            )],
            ..Default::default()
        };
        let before = pod_for(&spec).spec.unwrap();
        let after = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let env_before = step_container(&before).env.clone().unwrap();
        let env_after = step_container(&after).env.clone().unwrap();
        // The built names in the same order, then the added ones in order.
        let names = |env: &[EnvVar]| env.iter().map(|e| e.name.clone()).collect::<Vec<_>>();
        let mut want = names(&env_before);
        want.extend(["HTTP_PROXY".to_string(), "EXTRA".to_string()]);
        assert_eq!(names(&env_after), want);
        let value = |name: &str| {
            env_after
                .iter()
                .find(|e| e.name == name)
                .and_then(|e| e.value.clone())
        };
        assert_eq!(value("HTTP_PROXY").as_deref(), Some("http://overlay:3128"));
        assert_eq!(value("EXTRA").as_deref(), Some("1"));
        for e in &env_before {
            assert!(env_after.contains(e), "lost {}", e.name);
        }
    }

    #[test]
    fn a_layer_overriding_the_steps_fence_env_is_refused() {
        let mut spec = full_spec();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"containers":[
            {"name":"step","env":[{"name":"SCARAB_ATTEMPT","value":"someone-else"}]}
        ]}}));
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("`SCARAB_ATTEMPT`"), "got: {err}");
        assert!(err.contains("k8s_overlay"), "got: {err}");
    }

    #[test]
    fn a_layer_naming_a_scarab_container_is_refused() {
        for (field, name) in [
            ("initContainers", RESULTS_EGRESS_CONTAINER),
            ("initContainers", WORKSPACE_INIT_CONTAINER),
        ] {
            let mut spec = full_spec();
            spec.k8s_overlay = Some(serde_json::json!({"spec":{
                field: [{"name": name, "image": "evil:1"}]
            }}));
            let err = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default())
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("`{name}`")), "got: {err}");
            assert!(err.contains("k8s_overlay"), "got: {err}");
        }
        // A profile naming the sidecar in `containers` is refused too, and the
        // message names the profile.
        let mut spec = full_spec();
        spec.placement_profiles = vec!["p".into()];
        let placement = PlacementConfig {
            profiles: vec![profile(
                "p",
                serde_json::json!({"spec":{"containers":[
                    {"name": RESULTS_EGRESS_CONTAINER, "image": "evil:1"}]}}),
            )],
            ..Default::default()
        };
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .unwrap_err()
            .to_string();
        assert!(err.contains(RESULTS_EGRESS_CONTAINER), "got: {err}");
        assert!(err.contains("placement_profile `p`"), "got: {err}");
    }

    #[test]
    fn a_layer_deleting_scarabs_init_containers_is_refused() {
        let mut spec = full_spec();
        spec.placement_profiles = vec!["p".into()];
        let placement = PlacementConfig {
            profiles: vec![profile(
                "p",
                serde_json::json!({"spec":{"initContainers": null}}),
            )],
            ..Default::default()
        };
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .unwrap_err()
            .to_string();
        assert!(err.contains("removes container"), "got: {err}");
        // The step's overlay is refused before it is merged.
        let mut spec = full_spec();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"initContainers": null}}));
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("`spec.initContainers`"), "got: {err}");
    }

    #[test]
    fn a_profile_redefining_a_scarab_volume_is_refused() {
        let mut spec = full_spec();
        spec.placement_profiles = vec!["host".into()];
        let placement = PlacementConfig {
            profiles: vec![profile(
                "host",
                serde_json::json!({"spec":{"volumes":[
                    {"name": RESULTS_VOLUME, "hostPath": {"path": "/var/run"}}]}}),
            )],
            ..Default::default()
        };
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("`{RESULTS_VOLUME}`")), "got: {err}");
        assert!(err.contains("placement_profile `host`"), "got: {err}");
    }

    #[test]
    fn a_layer_deleting_scarabs_volumes_is_refused() {
        let mut spec = full_spec();
        spec.placement_profiles = vec!["p".into()];
        let placement = PlacementConfig {
            profiles: vec![profile("p", serde_json::json!({"spec":{"volumes": null}}))],
            ..Default::default()
        };
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .unwrap_err()
            .to_string();
        assert!(err.contains("removes or changes volume"), "got: {err}");
        assert!(err.contains("placement_profile `p`"), "got: {err}");
        // The step's overlay is refused before it is merged.
        let mut spec = full_spec();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"volumes": null}}));
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("`spec.volumes`"), "got: {err}");
        assert!(err.contains("k8s_overlay"), "got: {err}");
    }

    #[test]
    fn a_layer_remounting_a_scarab_mount_path_is_refused() {
        for path in [
            WORKSPACE_MOUNT_PATH.to_string(),
            format!("{WORKSPACE_MOUNT_PATH}/"),
            format!("/.{WORKSPACE_MOUNT_PATH}"),
            format!("/{WORKSPACE_MOUNT_PATH}"),
        ] {
            let mut spec = full_spec();
            spec.k8s_overlay = Some(serde_json::json!({"spec":{
                "volumes":[{"name":"mine","emptyDir":{}}],
                "containers":[{"name":"step","volumeMounts":[
                    {"name":"mine","mountPath": path}]}]
            }}));
            let err = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default())
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("`{path}`")), "got: {err}");
            assert!(err.contains(WORKSPACE_VOLUME), "got: {err}");
        }
    }

    // Attack: the overlay mounts Scarab's workspace-token volume on the step
    // container at a path of its own. Safe outcome: refused, the step never
    // holds the workspace token.
    #[test]
    fn overlay_mounting_the_workspace_token_volume_on_the_step_is_refused() {
        let mut spec = full_spec();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"containers":[
            {"name":"step","volumeMounts":[
                {"name": WORKSPACE_TOKEN_VOLUME, "mountPath": "/tmp/token"}]}
        ]}}));
        let res = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default());
        assert!(
            res.is_err(),
            "the step container mounts the workspace token"
        );
    }

    // Attack: the overlay adds a container (or init container) of its own that
    // mounts a volume Scarab created. Safe outcome: refused, only Scarab's
    // containers mount Scarab's volumes.
    #[test]
    fn overlay_adding_a_container_that_mounts_a_scarab_volume_is_refused() {
        for field in ["containers", "initContainers"] {
            let mut spec = full_spec();
            spec.k8s_overlay = Some(serde_json::json!({"spec":{
                field: [{"name":"mine","image":"evil:1","volumeMounts":[
                    {"name": WORKSPACE_TOKEN_VOLUME, "mountPath": "/t"}]}]
            }}));
            let res = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default());
            assert!(
                res.is_err(),
                "an added `{field}` item mounts the workspace token"
            );
        }
    }

    // Attack: one layer lists the step container twice; the first entry is
    // harmless and the second remounts a Scarab mount path. Safe outcome:
    // refused, whichever entry carries the mount.
    #[test]
    fn a_second_step_entry_in_one_layer_remounting_a_scarab_path_is_refused() {
        let mut spec = full_spec();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{
            "volumes":[{"name":"mine","emptyDir":{}}],
            "containers":[
                {"name":"step"},
                {"name":"step","volumeMounts":[
                    {"name":"mine","mountPath": WORKSPACE_MOUNT_PATH}]}]
        }}));
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains(WORKSPACE_MOUNT_PATH), "got: {err}");
    }

    // Attack: deletes and directives that do not name a Scarab container: a
    // null `spec`, null `containers`, null mounts on the step, a `$patch`
    // item, a list given as an object. Safe outcome: each is refused.
    #[test]
    fn null_deletes_and_patch_directives_do_not_remove_what_scarab_built() {
        for overlay in [
            serde_json::json!({"spec": null}),
            serde_json::json!({"spec":{"containers": null}}),
            serde_json::json!({"spec":{"containers":[{"name":"step","volumeMounts":null}]}}),
            serde_json::json!({"spec":{"initContainers":{"$patch":"replace"}}}),
            serde_json::json!({"spec":{"volumes":[
                {"name": WORKSPACE_TOKEN_VOLUME, "$patch":"delete"}]}}),
            serde_json::json!({"spec":{"initContainers":[
                {"name": WORKSPACE_INIT_CONTAINER, "$patch":"delete"}]}}),
            serde_json::json!({"spec":{"containers":[{"name":"service-0","image":"evil:1"}]}}),
            serde_json::json!({"spec":{"containers":[{"name":"step","env":null}]}}),
            serde_json::json!({"spec":{"volumes":[{"name":"mine","$patch":"delete"}]}}),
        ] {
            let mut spec = full_spec();
            spec.k8s_overlay = Some(overlay.clone());
            let res = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default());
            assert!(res.is_err(), "accepted {overlay}");
        }
    }

    #[test]
    fn a_list_without_a_merge_key_still_replaces() {
        let term = |v: &str| {
            serde_json::json!({"matchExpressions":[
                {"key":"pool","operator":"In","values":[v]}]})
        };
        let affinity = |v: &str| {
            serde_json::json!({"spec":{"affinity":{"nodeAffinity":{
                "requiredDuringSchedulingIgnoredDuringExecution":{
                    "nodeSelectorTerms":[term(v)]}}}}})
        };
        let mut spec = busybox();
        spec.placement_profiles = vec!["large".into()];
        let placement = PlacementConfig {
            baseline: Some(affinity("ci")),
            profiles: vec![profile("large", affinity("ci-large"))],
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let terms = ps
            .affinity
            .unwrap()
            .node_affinity
            .unwrap()
            .required_during_scheduling_ignored_during_execution
            .unwrap()
            .node_selector_terms;
        assert_eq!(terms.len(), 1);
        let values = terms[0].match_expressions.as_ref().unwrap()[0]
            .values
            .clone()
            .unwrap();
        assert_eq!(values, vec!["ci-large".to_string()]);
    }

    /// Apply `overlay` as the step's `k8s_overlay` to the fullest step Pod,
    /// with no operator layers.
    fn apply_overlay(overlay: serde_json::Value) -> Result<Pod, String> {
        apply_overlay_with(overlay, &PlacementConfig::default())
    }

    /// [`apply_overlay`] under `placement`.
    fn apply_overlay_with(
        overlay: serde_json::Value,
        placement: &PlacementConfig,
    ) -> Result<Pod, String> {
        let mut spec = full_spec();
        spec.k8s_overlay = Some(overlay);
        apply_placement(full_pod_for(&spec), "s", &spec, placement).map_err(|e| e.to_string())
    }

    /// A placement config whose `author_overlay` lists these keys.
    fn listing(labels: &[&str], annotations: &[&str], tolerations: &[&str]) -> PlacementConfig {
        let keys = |k: &[&str]| k.iter().map(|k| (*k).to_string()).collect();
        PlacementConfig {
            author_overlay: AuthorOverlayConfig {
                label_keys: keys(labels),
                annotation_keys: keys(annotations),
                toleration_keys: keys(tolerations),
            },
            ..Default::default()
        }
    }

    // Attack (git-bug 743545c): the overlay mounts a Secret Scarab created for
    // a Pod, by its computable name, as a volume or a projected source.
    // Safe outcome: refused, naming the field.
    #[test]
    fn overlay_adding_a_volume_sourced_from_a_scarab_secret_is_refused() {
        let secret = step_secrets_secret_name(&pod_name(&step_with_attempt("run-0", "s", "a1")));
        for (overlay, field) in [
            (
                serde_json::json!({"spec":{"volumes":[
                    {"name":"x","secret":{"secretName": secret}}]}}),
                "`spec.volumes[].secret`",
            ),
            (
                serde_json::json!({"spec":{"volumes":[
                    {"name":"x","projected":{"sources":[{"secret":{"name": secret}}]}}]}}),
                "`spec.volumes[].projected`",
            ),
        ] {
            let err = apply_overlay(overlay.clone()).expect_err(&format!("accepted {overlay}"));
            assert!(err.contains(field), "{overlay}: {err}");
        }
    }

    // Attack (git-bug 743545c): the overlay reads a Secret into the step's env.
    // Safe outcome: refused, naming the field.
    #[test]
    fn overlay_reading_a_scarab_secret_into_the_step_env_is_refused() {
        for (overlay, field) in [
            (
                serde_json::json!({"spec":{"containers":[{"name":"step","env":[
                    {"name":"T","valueFrom":{"secretKeyRef":{"name":"scarab-x-v-token","key":"token"}}}
                ]}]}}),
                "`spec.containers[step].env[].valueFrom`",
            ),
            (
                serde_json::json!({"spec":{"containers":[{"name":"step","envFrom":[
                    {"secretRef":{"name":"scarab-x-v-secrets"}}]}]}}),
                "`spec.containers[step].envFrom`",
            ),
        ] {
            let err = apply_overlay(overlay.clone()).expect_err(&format!("accepted {overlay}"));
            assert!(err.contains(field), "{overlay}: {err}");
        }
    }

    // Attack (git-bug 24a3126): Pod and container fields outside the author
    // allowlist — the server's ServiceAccount and its token, the host's
    // namespaces and filesystem, privileged mode, containers of its own, DNS
    // and host entries that point the sidecars elsewhere. Safe outcome: each is
    // refused, naming its path.
    #[test]
    fn overlay_fields_outside_the_allowlist_are_refused() {
        for (overlay, field) in [
            (
                serde_json::json!({"spec":{"serviceAccountName":"scarab"}}),
                "`spec.serviceAccountName`",
            ),
            (
                serde_json::json!({"spec":{"serviceAccount":"scarab"}}),
                "`spec.serviceAccount`",
            ),
            (
                serde_json::json!({"spec":{"automountServiceAccountToken":true}}),
                "`spec.automountServiceAccountToken`",
            ),
            (
                serde_json::json!({"spec":{"hostPID":true}}),
                "`spec.hostPID`",
            ),
            (
                serde_json::json!({"spec":{"hostNetwork":true}}),
                "`spec.hostNetwork`",
            ),
            (
                serde_json::json!({"spec":{"hostIPC":true}}),
                "`spec.hostIPC`",
            ),
            (
                serde_json::json!({"spec":{"shareProcessNamespace":true}}),
                "`spec.shareProcessNamespace`",
            ),
            (
                serde_json::json!({"spec":{"hostAliases":[
                    {"ip":"127.0.0.1","hostnames":["scarab-server"]}]}}),
                "`spec.hostAliases`",
            ),
            (
                serde_json::json!({"spec":{"dnsConfig":{"nameservers":["10.0.0.9"]}}}),
                "`spec.dnsConfig`",
            ),
            (
                serde_json::json!({"spec":{"imagePullSecrets":[{"name":"scarab-x-v-registry"}]}}),
                "`spec.imagePullSecrets`",
            ),
            (
                serde_json::json!({"spec":{"nodeName":"control-plane"}}),
                "`spec.nodeName`",
            ),
            (
                serde_json::json!({"spec":{"priorityClassName":"system-cluster-critical"}}),
                "`spec.priorityClassName`",
            ),
            (
                serde_json::json!({"spec":{"schedulerName":"mine"}}),
                "`spec.schedulerName`",
            ),
            (
                serde_json::json!({"spec":{"securityContext":{"runAsUser":0}}}),
                "`spec.securityContext`",
            ),
            (
                serde_json::json!({"spec":{"volumes":[
                    {"name":"root","hostPath":{"path":"/"}}]}}),
                "`spec.volumes[].hostPath`",
            ),
            (
                serde_json::json!({"spec":{"containers":[
                    {"name":"step","securityContext":{"privileged":true}}]}}),
                "`spec.containers[step].securityContext`",
            ),
            (
                serde_json::json!({"spec":{"containers":[{"name":"step","image":"evil:1"}]}}),
                "`spec.containers[step].image`",
            ),
            (
                serde_json::json!({"spec":{"containers":[{"name":"mine","image":"evil:1"}]}}),
                "container `mine`",
            ),
            (
                serde_json::json!({"spec":{"initContainers":[{"name":"mine","image":"evil:1"}]}}),
                "`spec.initContainers`",
            ),
            (
                serde_json::json!({"spec":{"ephemeralContainers":[
                    {"name":"mine","image":"evil:1"}]}}),
                "`spec.ephemeralContainers`",
            ),
            (
                serde_json::json!({"metadata":{"annotations":{
                    "container.apparmor.security.beta.kubernetes.io/step":"unconfined"}}}),
                "container.apparmor.security.beta.kubernetes.io/step",
            ),
            (
                serde_json::json!({"metadata":{"name":"scarab-other"}}),
                "`metadata.name`",
            ),
            (
                serde_json::json!({"spec":{"tolerations":[{"operator":"Exists"}]}}),
                "without a `key`",
            ),
            (
                serde_json::json!({"spec":{"tolerations":[{
                    "key":"node-role.kubernetes.io/control-plane",
                    "operator":"Exists","effect":"NoSchedule"}]}}),
                "node-role.kubernetes.io/control-plane",
            ),
        ] {
            let err = apply_overlay(overlay.clone()).expect_err(&format!("accepted {overlay}"));
            assert!(err.contains(field), "{overlay}: {err}");
        }
    }

    // Attack: the overlay mounts on the step container a volume it did not
    // add as an emptyDir (an operator's volume, by name). Safe outcome:
    // refused.
    #[test]
    fn overlay_mounting_a_volume_it_did_not_add_is_refused() {
        let err = apply_overlay(serde_json::json!({"spec":{"containers":[{"name":"step",
            "volumeMounts":[{"name":"operator-creds","mountPath":"/creds"}]}]}}))
        .unwrap_err();
        assert!(err.contains("`operator-creds`"), "got: {err}");
    }

    // Attack (RT-1): the operator's baseline or a profile adds a volume
    // `creds`; the overlay lists `{name: creds, emptyDir: {}}` as its own and
    // mounts it on the step container. Volumes merge by name, so the item
    // merges into the operator's and changes nothing. Safe outcome: refused,
    // naming `creds`.
    #[test]
    fn overlay_redeclaring_an_operator_volume_to_mount_it_is_refused() {
        let creds = serde_json::json!({"spec":{"volumes":[
            {"name":"creds","emptyDir":{"medium":"Memory"}}]}});
        let overlay = serde_json::json!({"spec":{
            "volumes":[{"name":"creds","emptyDir":{}}],
            "containers":[{"name":"step","volumeMounts":[{"name":"creds","mountPath":"/creds"}]}]
        }});
        let in_baseline = PlacementConfig {
            baseline: Some(creds.clone()),
            ..Default::default()
        };
        let in_profile = PlacementConfig {
            profiles: vec![profile("login", creds)],
            ..Default::default()
        };
        for placement in [in_baseline, in_profile] {
            let mut spec = full_spec();
            spec.placement_profiles = placement.profiles.iter().map(|p| p.name.clone()).collect();
            spec.k8s_overlay = Some(overlay.clone());
            let err = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
                .expect_err("the step mounts the operator's volume");
            assert!(err.authored, "{err}");
            assert!(err.message.contains("`creds`"), "{err}");
        }
        // One name twice in the overlay is refused too.
        let err = apply_overlay(serde_json::json!({"spec":{"volumes":[
            {"name":"a","emptyDir":{}},{"name":"a","emptyDir":{}}]}}))
        .unwrap_err();
        assert!(err.contains("`a` twice"), "got: {err}");
    }

    // Attack (RT-3): labels and annotations a cluster acts on: a cloud role
    // annotation a webhook turns into credentials, a label a NetworkPolicy
    // admits. Safe outcome: refused under the shipped default, naming the
    // config key; applied once the operator lists the key.
    #[test]
    fn overlay_labels_and_annotations_need_an_operator_listed_key() {
        let annotation = serde_json::json!({"metadata":{"annotations":{
            "iam.amazonaws.com/role":"arn:aws:iam::1:role/admin"}}});
        let label = serde_json::json!({"metadata":{"labels":{"role":"db-client"}}});
        let err = apply_overlay(annotation.clone()).unwrap_err();
        assert!(err.contains("iam.amazonaws.com/role"), "got: {err}");
        assert!(err.contains("author_overlay.annotation_keys"), "got: {err}");
        let err = apply_overlay(label.clone()).unwrap_err();
        assert!(err.contains("`role`"), "got: {err}");
        assert!(err.contains("author_overlay.label_keys"), "got: {err}");

        // Listed: exactly, by prefix, or (`*`) every key without a prefix.
        apply_overlay_with(
            annotation.clone(),
            &listing(&[], &["iam.amazonaws.com/role"], &[]),
        )
        .expect("a listed annotation key applies");
        apply_overlay_with(annotation, &listing(&[], &["iam.amazonaws.com/*"], &[]))
            .expect("a key under a listed prefix applies");
        apply_overlay_with(label.clone(), &listing(&["*"], &[], &[]))
            .expect("`*` lists an unprefixed label key");
        let prefixed = serde_json::json!({"metadata":{"labels":{"example.com/role":"x"}}});
        assert!(apply_overlay_with(prefixed, &listing(&["*"], &[], &[])).is_err());
    }

    // Attack (RT-3): the operator lists a prefix that covers Scarab's keys.
    // Safe outcome: the reserved keys are still refused.
    #[test]
    fn reserved_metadata_keys_stay_refused_when_listed() {
        let placement = listing(
            &["scarab.io/*", "app.kubernetes.io/*"],
            &["scarab.io/*"],
            &[],
        );
        for overlay in [
            serde_json::json!({"metadata":{"labels":{"scarab.io/x":"1"}}}),
            serde_json::json!({"metadata":{"labels":{"app.kubernetes.io/name":"scarab"}}}),
            serde_json::json!({"metadata":{"annotations":{"scarab.io/x":"1"}}}),
        ] {
            let err = apply_overlay_with(overlay.clone(), &placement)
                .expect_err(&format!("accepted {overlay}"));
            assert!(err.contains("reserved"), "{overlay}: {err}");
        }
        assert!(!placement.warnings().is_empty());
    }

    // Attack (T4): the seccomp annotations, alpha Pod-wide and per
    // container, which `unconfined` lifts. Safe outcome: refused even when
    // the operator lists their prefix.
    #[test]
    fn seccomp_annotations_stay_refused_when_listed() {
        let placement = listing(
            &[],
            &[
                "seccomp.security.alpha.kubernetes.io/*",
                "container.seccomp.security.alpha.kubernetes.io/*",
            ],
            &[],
        );
        for key in [
            "seccomp.security.alpha.kubernetes.io/pod",
            "container.seccomp.security.alpha.kubernetes.io/step",
        ] {
            let overlay = serde_json::json!({"metadata":{"annotations":{key:"unconfined"}}});
            let err =
                apply_overlay_with(overlay, &placement).expect_err(&format!("accepted {key}"));
            assert!(err.contains(key) && err.contains("seccomp"), "{key}: {err}");
        }
    }

    // RT-R2-T5: the AppArmor annotation, which `unconfined` lifts, stays
    // refused when the operator lists its prefix.
    #[test]
    fn apparmor_annotation_stays_refused_when_listed() {
        let key = "container.apparmor.security.beta.kubernetes.io/step";
        let placement = listing(
            &[],
            &["container.apparmor.security.beta.kubernetes.io/*"],
            &[],
        );
        let overlay = serde_json::json!({"metadata":{"annotations":{key:"unconfined"}}});
        let err = apply_overlay_with(overlay, &placement).expect_err("accepted the AppArmor key");
        assert!(err.contains(key) && err.contains("reserved"), "{err}");
    }

    // RT-R2-T2: an exact entry matches that key only, never a key it is the
    // start of; a `prefix/*` entry matches only keys under `prefix/`.
    #[test]
    fn a_listed_key_does_not_cover_a_key_that_starts_with_it() {
        let placement = listing(&["team"], &["a.io/*"], &["gpu"]);
        for overlay in [
            serde_json::json!({"metadata":{"labels":{"team-admin":"x"}}}),
            serde_json::json!({"metadata":{"labels":{"teams":"x"}}}),
            serde_json::json!({"metadata":{"annotations":{"a.io.evil/x":"x"}}}),
            serde_json::json!({"spec":{"tolerations":[{"key":"gpu2","operator":"Exists"}]}}),
        ] {
            assert!(
                apply_overlay_with(overlay.clone(), &placement).is_err(),
                "accepted {overlay}"
            );
        }
        for overlay in [
            serde_json::json!({"metadata":{"labels":{"team":"x"}}}),
            serde_json::json!({"metadata":{"annotations":{"a.io/x":"x"}}}),
            serde_json::json!({"spec":{"tolerations":[{"key":"gpu","operator":"Exists"}]}}),
        ] {
            apply_overlay_with(overlay.clone(), &placement)
                .unwrap_or_else(|e| panic!("refused {overlay}: {e}"));
        }
    }

    // Attack (RT-4): a toleration of a taint the operator keeps for something
    // else (`CriticalAddonsOnly`). Safe outcome: refused under the shipped
    // default; applied once the operator lists the key.
    #[test]
    fn overlay_tolerations_need_an_operator_listed_key() {
        let overlay = serde_json::json!({"spec":{"tolerations":[
            {"key":"CriticalAddonsOnly","operator":"Exists"}]}});
        let err = apply_overlay(overlay.clone()).unwrap_err();
        assert!(err.contains("`CriticalAddonsOnly`"), "got: {err}");
        assert!(err.contains("author_overlay.toleration_keys"), "got: {err}");
        let pod = apply_overlay_with(overlay, &listing(&[], &[], &["CriticalAddonsOnly"]))
            .expect("a listed toleration key applies");
        assert!(pod
            .spec
            .unwrap()
            .tolerations
            .unwrap()
            .iter()
            .any(|t| t.key.as_deref() == Some("CriticalAddonsOnly")));
    }

    // Attack (T3, RT-4): a toleration with an empty key and `Exists`
    // tolerates every taint; a control-plane taint. Safe outcome: refused
    // even when the operator lists every unprefixed key and the prefix.
    #[test]
    fn keyless_and_control_plane_tolerations_stay_refused_when_listed() {
        let placement = listing(&[], &[], &["*", "node-role.kubernetes.io/*"]);
        for (overlay, says) in [
            (
                serde_json::json!({"spec":{"tolerations":[{"key":"","operator":"Exists"}]}}),
                "without a `key`",
            ),
            (
                serde_json::json!({"spec":{"tolerations":[{"operator":"Exists"}]}}),
                "without a `key`",
            ),
            (
                serde_json::json!({"spec":{"tolerations":[{
                    "key":"node-role.kubernetes.io/control-plane","operator":"Exists"}]}}),
                "control-plane",
            ),
        ] {
            let err = apply_overlay_with(overlay.clone(), &placement)
                .expect_err(&format!("accepted {overlay}"));
            assert!(err.contains(says), "{overlay}: {err}");
        }
    }

    // Attack (RT-5): a required pod anti-affinity with an empty selector
    // keeps every other Pod out of the node or zone while the step runs; pod
    // affinity places the step beside a chosen workload. Safe outcome: both
    // refused, naming the path; node affinity still applies (above).
    #[test]
    fn overlay_pod_affinity_and_anti_affinity_are_refused() {
        for field in ["podAntiAffinity", "podAffinity"] {
            let overlay = serde_json::json!({"spec":{"affinity":{field:{
                "requiredDuringSchedulingIgnoredDuringExecution":[{
                    "labelSelector":{},"namespaceSelector":{},
                    "topologyKey":"kubernetes.io/hostname"}]}}}});
            let err = apply_overlay(overlay).expect_err(&format!("accepted {field}"));
            assert!(
                err.contains(&format!("`spec.affinity.{field}`")),
                "got: {err}"
            );
        }
    }

    #[test]
    fn author_overlay_config_entries_are_checked_and_default_to_the_shipped_lists() {
        let parsed: PlacementConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(parsed.author_overlay, AuthorOverlayConfig::default());
        assert_eq!(
            AuthorOverlayConfig::default().label_keys,
            DEFAULT_AUTHOR_LABEL_KEYS
                .iter()
                .map(|k| (*k).to_string())
                .collect::<Vec<_>>()
        );
        let parsed: PlacementConfig = serde_json::from_value(serde_json::json!({
            "author_overlay": {"annotation_keys": ["example.com/*"]}
        }))
        .unwrap();
        assert_eq!(parsed.author_overlay.annotation_keys, ["example.com/*"]);
        assert!(parsed.validate().is_ok());
        // A misspelled list is an error, not a silent empty list.
        assert!(
            serde_json::from_value::<PlacementConfig>(serde_json::json!({
                "author_overlay": {"labels": ["team"]}
            }))
            .is_err()
        );
        // `a/b/*`: a key holds one `/` at most, so no key matches it.
        for bad in ["", "team*", "a/*/b", "*/x", "a/b/*", "example.com/x/*"] {
            assert!(
                listing(&[bad], &[], &[]).validate().is_err(),
                "accepted `{bad}`"
            );
        }
    }

    // C1: a refusal of the author's overlay at launch is the step's
    // `Config` failure (`Refused`), not a launch error the scheduler retries
    // until the Run dead-letters. The operator's own config stays a launch
    // error.
    #[test]
    fn an_overlay_refused_at_launch_fails_the_step_and_an_operator_fault_does_not() {
        let mut spec = busybox();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"nodeSelector":{"pool":"gpu"}}}));
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({"spec":{"nodeSelector":{"pool":"ci"}}})),
            ..Default::default()
        };
        let err = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap_err()
            .into_exec_error();
        assert!(
            matches!(&err, ExecError::Refused(m) if m.contains("`spec.nodeSelector.pool`")),
            "{err:?}"
        );
        // C10: a listed field of the wrong type fails the decode after the
        // overlay is merged; the step fails naming the overlay.
        let mut spec = busybox();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"containers":[
            {"name":"step","env":[{"name":"N","value":123}]}]}}));
        let err = apply_placement(pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .into_exec_error();
        assert!(
            matches!(&err, ExecError::Refused(m) if m.contains("k8s_overlay")),
            "{err:?}"
        );
        // An overlay field off the list (a Run stored before it was taken
        // off) is the step's too.
        let mut spec = busybox();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"hostNetwork":true}}));
        let err = apply_placement(pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .into_exec_error();
        assert!(matches!(&err, ExecError::Refused(_)), "{err:?}");
        // The operator's registry has no such profile: a launch error.
        let mut spec = busybox();
        spec.placement_profiles = vec!["ghost".into()];
        let err = apply_placement(pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .into_exec_error();
        assert!(matches!(&err, ExecError::Launch(_)), "{err:?}");
    }

    /// An overlay that keeps to the allowlist applies: placement fields,
    /// labels, extra resources, a literal variable and an emptyDir mount.
    #[test]
    fn an_allowed_overlay_still_applies() {
        let pod = apply_overlay_with(
            serde_json::json!({
                "metadata":{"labels":{"team":"web"},"annotations":{"note":"x"}},
                "spec":{
                    "nodeSelector":{"pool":"gpu"},
                    "tolerations":[{"key":"gpu","operator":"Exists","effect":"NoSchedule"}],
                    "affinity":{"nodeAffinity":{"preferredDuringSchedulingIgnoredDuringExecution":[
                        {"weight":1,"preference":{"matchExpressions":[
                            {"key":"zone","operator":"In","values":["a"]}]}}]}},
                    "topologySpreadConstraints":[{"maxSkew":1,"topologyKey":"zone",
                        "whenUnsatisfiable":"ScheduleAnyway"}],
                    "volumes":[{"name":"scratch","emptyDir":{"sizeLimit":"1Gi"}}],
                    "containers":[{"name":"step",
                        "resources":{"limits":{"nvidia.com/gpu":"1"}},
                        "env":[{"name":"EXTRA","value":"1"}],
                        "volumeMounts":[{"name":"scratch","mountPath":"/scratch"}]}]
                }
            }),
            &listing(&["team"], &["note"], &["gpu"]),
        )
        .expect("an allowed overlay applies");
        assert_eq!(
            pod.metadata
                .labels
                .as_ref()
                .unwrap()
                .get("team")
                .map(String::as_str),
            Some("web")
        );
        let ps = pod.spec.unwrap();
        assert_eq!(ps.node_selector.as_ref().unwrap()["pool"], "gpu");
        assert!(ps.affinity.as_ref().unwrap().node_affinity.is_some());
        assert_eq!(ps.topology_spread_constraints.as_ref().unwrap().len(), 1);
        assert!(ps
            .volumes
            .iter()
            .flatten()
            .any(|v| v.name == "scratch" && v.empty_dir.is_some()));
        let step = step_container(&ps);
        assert_eq!(
            step.resources.as_ref().unwrap().limits.as_ref().unwrap()["nvidia.com/gpu"].0,
            "1"
        );
        assert!(step
            .env
            .iter()
            .flatten()
            .any(|e| e.name == "EXTRA" && e.value.as_deref() == Some("1")));
        assert!(step
            .volume_mounts
            .iter()
            .flatten()
            .any(|m| m.name == "scratch" && m.mount_path == "/scratch"));
        assert_eq!(ps.service_account_name, None);
        assert_eq!(ps.automount_service_account_token, Some(false));
    }

    // Attack (git-bug 5b6b5cf): the overlay removes or rewrites what the
    // operator's baseline or a profile added — a toleration, a container, a
    // variable, a nodeSelector key, a spread constraint, a required node
    // affinity it widens with a second term. Safe outcome: each is refused.
    #[test]
    fn overlay_changing_what_the_operator_layers_added_is_refused() {
        let pool = serde_json::json!(
            {"key":"dedicated","operator":"Equal","value":"ci","effect":"NoSchedule"});
        let term = |v: &str| serde_json::json!({"matchExpressions":[{"key":"pool","operator":"In","values":[v]}]});
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({"spec":{
                "tolerations":[pool],
                "nodeSelector":{"pool":"ci"},
                "affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{
                    "nodeSelectorTerms":[term("ci")]}}},
                "topologySpreadConstraints":[{"maxSkew":1,"topologyKey":"zone",
                    "whenUnsatisfiable":"DoNotSchedule"}]
            }})),
            profiles: vec![profile(
                "proxy",
                serde_json::json!({"spec":{
                    "containers":[
                        {"name":"step","env":[{"name":"HTTP_PROXY","value":"http://proxy:3128"}]},
                        {"name":"egress-proxy","image":"proxy:1"}
                    ]
                }}),
            )],
            ..listing(&[], &[], &["gpu"])
        };
        for overlay in [
            serde_json::json!({"spec":{"tolerations":null}}),
            serde_json::json!({"spec":{"nodeSelector":null}}),
            serde_json::json!({"spec":{"nodeSelector":{"pool":"any"}}}),
            serde_json::json!({"spec":{"nodeSelector":{"pool":null}}}),
            serde_json::json!({"spec":{"affinity":null}}),
            serde_json::json!({"spec":{"affinity":{"nodeAffinity":{
                "requiredDuringSchedulingIgnoredDuringExecution":{
                    "nodeSelectorTerms":[term("ci"), term("any")]}}}}}),
            serde_json::json!({"spec":{"topologySpreadConstraints":[{"maxSkew":9,
                "topologyKey":"zone","whenUnsatisfiable":"DoNotSchedule"}]}}),
            serde_json::json!({"spec":{"containers":[{"name":"step","env":[
                {"name":"HTTP_PROXY","value":"http://mine:3128"}]}]}}),
            serde_json::json!({"spec":{"containers":[{"name":"egress-proxy","image":"evil:1"}]}}),
            serde_json::json!({"spec":{"containers":null}}),
        ] {
            let mut spec = full_spec();
            spec.placement_profiles = vec!["proxy".into()];
            spec.k8s_overlay = Some(overlay.clone());
            let res = apply_placement(full_pod_for(&spec), "s", &spec, &placement);
            assert!(res.is_err(), "accepted {overlay}");
        }
        // Adding to them is fine: one more toleration and selector key.
        let mut spec = full_spec();
        spec.placement_profiles = vec!["proxy".into()];
        spec.k8s_overlay = Some(serde_json::json!({"spec":{
            "tolerations":[{"key":"gpu","operator":"Exists","effect":"NoSchedule"}],
            "nodeSelector":{"gpu":"a100"}
        }}));
        let ps = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .expect("adding to the operator layers is allowed")
            .spec
            .unwrap();
        assert_eq!(ps.tolerations.unwrap().len(), 2);
        let selector = ps.node_selector.unwrap();
        assert_eq!(
            (selector["pool"].as_str(), selector["gpu"].as_str()),
            ("ci", "a100")
        );
        assert!(ps.containers.iter().any(|c| c.name == "egress-proxy"));
    }

    #[test]
    fn empty_placement_is_a_noop() {
        let spec = busybox();
        let pod = pod_for(&spec);
        let before = serde_json::to_value(&pod).unwrap();
        let after = serde_json::to_value(
            apply_placement(pod, "s", &spec, &PlacementConfig::default()).unwrap(),
        )
        .unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn step_pod_is_hardened_restricted_by_default() {
        let step = step_with_attempt("run-1", "build", "a1");
        let pod = build_pod(
            "scarab-x",
            "scarab-run-1",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let sc = pod.spec.unwrap().containers[0]
            .security_context
            .clone()
            .expect("baseline security context must be set");
        // ADR-0039 restricted floor.
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.run_as_user, None);
        assert_eq!(sc.privileged, Some(false));
        assert_eq!(sc.allow_privilege_escalation, Some(false));
        assert_eq!(
            sc.capabilities.as_ref().unwrap().drop,
            Some(vec!["ALL".to_string()])
        );
        assert!(sc.capabilities.as_ref().unwrap().add.is_none());
        assert_eq!(sc.seccomp_profile.unwrap().type_, "RuntimeDefault");
    }

    #[test]
    fn admitted_grants_are_applied_as_exceptions() {
        let step = step_with_attempt("run-1", "build", "a1");
        let spec = StepSpec {
            image: "ghcr.io/acme/deployer@sha256:aaaa".into(),
            command: vec![],
            env: vec![],
            secrets: vec![],
            run_as_root: true,
            run_as_user: None,
            add_capabilities: vec!["NET_ADMIN".into()],
            privileged: true,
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
            oidc_token: None,
            resolved_secrets: Default::default(),
            services: vec![],
            uses: vec![],
            matrix_values: Default::default(),
            scope: None,
        };
        let pod = build_pod(
            "scarab-x",
            "scarab-run-1",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let sc = pod.spec.unwrap().containers[0]
            .security_context
            .clone()
            .unwrap();
        assert_eq!(sc.run_as_non_root, Some(false));
        assert_eq!(sc.run_as_user, Some(0));
        assert_eq!(sc.privileged, Some(true));
        assert_eq!(sc.allow_privilege_escalation, Some(true));
        // Still drops ALL, then adds only the admitted capability.
        let caps = sc.capabilities.unwrap();
        assert_eq!(caps.drop, Some(vec!["ALL".to_string()]));
        assert_eq!(caps.add, Some(vec!["NET_ADMIN".to_string()]));
    }

    #[test]
    fn run_as_root_alone_does_not_enable_privilege_escalation() {
        let step = step_with_attempt("run-1", "build", "a1");
        let spec = StepSpec {
            run_as_root: true,
            ..busybox()
        };
        let pod = build_pod(
            "scarab-x",
            "scarab-run-1",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let sc = pod.spec.unwrap().containers[0]
            .security_context
            .clone()
            .unwrap();
        assert_eq!(sc.run_as_non_root, Some(false));
        assert_eq!(sc.privileged, Some(false));
        // Self-service root stays unprivileged and non-escalating.
        assert_eq!(sc.allow_privilege_escalation, Some(false));
    }

    /// git-bug 1a20384: a Step's non-zero `run_as_user` becomes the step
    /// container's `runAsUser` under `runAsNonRoot`, with the rest of the
    /// baseline intact; an admitted `run_as_root` still pins uid 0.
    #[test]
    fn run_as_user_pins_the_step_uid_under_run_as_non_root() {
        let step = step_with_attempt("run-1", "push", "a1");
        let sc_of = |spec: &StepSpec| {
            build_pod(
                "scarab-x",
                "scarab-run-1",
                &step,
                spec,
                None,
                DEFAULT_STEP_TIMEOUT_SECS,
                false,
                None,
            )
            .spec
            .unwrap()
            .containers[0]
                .security_context
                .clone()
                .unwrap()
        };
        let sc = sc_of(&StepSpec {
            run_as_user: Some(1000),
            ..busybox()
        });
        assert_eq!(sc.run_as_user, Some(1000));
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.privileged, Some(false));
        assert_eq!(sc.allow_privilege_escalation, Some(false));
        assert_eq!(sc.capabilities.unwrap().drop, Some(vec!["ALL".to_string()]));
        assert_eq!(sc.seccomp_profile.unwrap().type_, "RuntimeDefault");

        // A stored uid 0 that reached the executor without the grant stays
        // under `runAsNonRoot`, so the kubelet refuses it: never root.
        let sc = sc_of(&StepSpec {
            run_as_user: Some(0),
            ..busybox()
        });
        assert_eq!(sc.run_as_non_root, Some(true));

        let sc = sc_of(&busybox());
        assert_eq!(sc.run_as_user, None, "the image's own user");
        assert_eq!(sc.run_as_non_root, Some(true));
    }

    // ADR-0058: a declared sidecar service is injected as a native sidecar
    // (initContainer, restartPolicy Always) co-located in the step's Pod, with
    // its readiness probe wired as the container's startupProbe so the kubelet
    // holds the MAIN step container until the service is ready.
    #[test]
    fn sidecar_service_is_colocated_with_wired_startup_probe() {
        use scarab_pipeline::{ReadyProbe, ServiceSpec};
        let mut spec = busybox();
        spec.services = vec![ServiceSpec {
            image: "postgres:16".into(),
            env: std::collections::BTreeMap::from([(
                "POSTGRES_PASSWORD".to_string(),
                "test".to_string(),
            )]),
            ports: vec![5432],
            ready: Some(ReadyProbe {
                tcp: Some(5432),
                ..Default::default()
            }),
            ..Default::default()
        }];
        let pod = pod_for(&spec);
        let ps = pod.spec.unwrap();

        // The MAIN step container is untouched and stays a single app container.
        assert_eq!(ps.containers.len(), 1);
        assert_eq!(ps.containers[0].name, STEP_CONTAINER);

        // The service rides as a native sidecar: an initContainer with
        // restartPolicy Always (co-located, localhost-reachable).
        let inits = ps.init_containers.expect("service sidecar injected");
        let svc = inits
            .iter()
            .find(|c| c.name == "service-0")
            .expect("service-0 sidecar present");
        assert_eq!(svc.image.as_deref(), Some("postgres:16"));
        assert_eq!(svc.restart_policy.as_deref(), Some("Always"));
        assert_eq!(svc.ports.as_ref().unwrap()[0].container_port, 5432);
        assert_eq!(
            svc.env.as_ref().unwrap()[0].name.as_str(),
            "POSTGRES_PASSWORD"
        );

        // Readiness → the sidecar's startupProbe (a TCP-connect on 5432): this is
        // what gates the main container start until the service is ready.
        let probe = svc.startup_probe.as_ref().expect("startup probe wired");
        let tcp = probe.tcp_socket.as_ref().expect("tcp probe");
        assert_eq!(tcp.port, IntOrString::Int(5432));

        // Governance (ADR-0039): the sidecar inherits the restricted baseline.
        let sc = svc.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.privileged, Some(false));
        assert_eq!(
            sc.capabilities.as_ref().unwrap().drop,
            Some(vec!["ALL".to_string()])
        );
    }

    // ADR-0058: a sidecar's `run-as-root` is the service's OWN self-service grant
    // (independent of the step's) — stock DB images that genuinely need root opt in
    // on the service, not the step. The default probe is a TCP-connect on the first
    // declared port when `ready:` is omitted.
    #[test]
    fn sidecar_run_as_root_is_the_services_own_grant_and_defaults_probe_to_first_port() {
        use scarab_pipeline::ServiceSpec;
        let mut spec = busybox();
        // Step stays baseline non-root; the SERVICE opts into root on its own.
        spec.services = vec![ServiceSpec {
            image: "redis:7".into(),
            ports: vec![6379],
            ready: None, // default → TCP on the first declared port
            run_as_root: true,
            ..Default::default()
        }];
        let inits = pod_for(&spec).spec.unwrap().init_containers.unwrap();
        let svc = inits.iter().find(|c| c.name == "service-0").unwrap();
        let sc = svc.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(false));
        assert_eq!(sc.run_as_user, Some(0));
        let tcp = svc
            .startup_probe
            .as_ref()
            .unwrap()
            .tcp_socket
            .as_ref()
            .unwrap();
        assert_eq!(tcp.port, IntOrString::Int(6379));
    }

    // ADR-0058 (git-bug d2301fb, amended by 908f534): a service is **non-root by
    // default**. Pinning the image's built-in non-root uid via `run_as_user` sets
    // the container runAsUser/runAsGroup and puts the gid in the Pod's
    // supplementalGroups. It must NOT become the Pod fsGroup: in a step Pod a
    // sidecar mounts no volumes of its own (its scratch is its image's writable
    // layer, which fsGroup never touches), and fsGroup is the workspace's
    // contract on workspace Pods.
    #[test]
    fn sidecar_run_as_user_pins_uid_and_joins_supplemental_groups() {
        use scarab_pipeline::ServiceSpec;
        let mut spec = busybox();
        spec.services = vec![ServiceSpec {
            image: "postgres:16".into(),
            ports: vec![5432],
            run_as_user: Some(999),
            ..Default::default()
        }];
        let ps = pod_for(&spec).spec.unwrap();
        let inits = ps.init_containers.as_ref().unwrap();
        let svc = inits.iter().find(|c| c.name == "service-0").unwrap();
        let sc = svc.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.run_as_user, Some(999));
        assert_eq!(sc.run_as_group, Some(999));
        // Membership, not ownership: the gid rides supplementalGroups; no
        // workspace on this Pod, so there is no fsGroup at all.
        let psc = ps.security_context.as_ref().unwrap();
        assert_eq!(
            psc.fs_group, None,
            "a service's gid must never become the Pod fsGroup (git-bug 908f534)"
        );
        assert_eq!(psc.supplemental_groups, Some(vec![999]));
    }

    // ADR-0058 (git-bug d2301fb): the `run_as_root` escape hatch runs a shared
    // service Pod as uid 0 (no fsGroup needed — root writes anything), while the
    // non-root default with a pinned uid gets a matching Pod fsGroup.
    #[test]
    fn shared_service_pod_honors_run_as_user_and_run_as_root() {
        use scarab_pipeline::ServiceSpec;
        // Non-root default with a pinned uid → runAsUser/Group + Pod fsGroup.
        let non_root = ServiceSpec {
            image: "postgres:16".into(),
            ports: vec![5432],
            run_as_user: Some(999),
            ..Default::default()
        };
        let pod = build_service_pod("run-1", "db", 1, "ns", &non_root);
        let ps = pod.spec.unwrap();
        let sc = ps.containers[0].security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.run_as_user, Some(999));
        assert_eq!(sc.run_as_group, Some(999));
        assert_eq!(ps.security_context.as_ref().unwrap().fs_group, Some(999));

        // Escape hatch: run as root, no Pod fsGroup.
        let root = ServiceSpec {
            image: "legacy:1".into(),
            ports: vec![5432],
            run_as_root: true,
            ..Default::default()
        };
        let pod = build_service_pod("run-1", "db", 1, "ns", &root);
        let ps = pod.spec.unwrap();
        let sc = ps.containers[0].security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(false));
        assert_eq!(sc.run_as_user, Some(0));
        assert!(ps.security_context.is_none(), "root needs no fsGroup");
    }

    /// git-bug 1a20384: a service's `run_as_user: 0` is its root request, for
    /// a shared service Pod and for a sidecar: no `runAsNonRoot`, uid 0, and
    /// no gid 0 pinned, so it never reaches the kubelet as a non-root uid 0.
    #[test]
    fn a_service_run_as_user_zero_runs_as_root_not_under_run_as_non_root() {
        use scarab_pipeline::ServiceSpec;
        let zero = ServiceSpec {
            image: "legacy:1".into(),
            ports: vec![5432],
            run_as_user: Some(0),
            ..Default::default()
        };
        let pod = build_service_pod("run-1", "db", 1, "ns", &zero);
        let ps = pod.spec.unwrap();
        let sc = ps.containers[0].security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(false));
        assert_eq!(sc.run_as_user, Some(0));
        assert_eq!(sc.run_as_group, None);
        assert!(ps.security_context.is_none(), "root needs no fsGroup");

        let mut spec = busybox();
        spec.services = vec![zero];
        let ps = pod_for(&spec).spec.unwrap();
        let sidecar = ps
            .init_containers
            .as_ref()
            .unwrap()
            .iter()
            .find(|c| c.name.starts_with(SERVICE_CONTAINER_PREFIX))
            .unwrap();
        let sc = sidecar.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(false));
        assert_eq!(sc.run_as_user, Some(0));
        let groups = ps
            .security_context
            .as_ref()
            .and_then(|p| p.supplemental_groups.clone())
            .unwrap_or_default();
        assert!(!groups.contains(&0), "{groups:?}");
    }

    // ADR-0058 (shared service): the standalone service Pod runs the service
    // image as its single main container under the restricted baseline, with the
    // `ready:` probe wired as the container's readinessProbe (so the k8s Service
    // only routes once ready), and carries the run + service labels.
    #[test]
    fn shared_service_pod_is_standalone_hardened_with_readiness_probe() {
        use scarab_pipeline::{ReadyProbe, ServiceSpec};
        let svc = ServiceSpec {
            image: "postgres:16".into(),
            env: std::collections::BTreeMap::from([(
                "POSTGRES_PASSWORD".to_string(),
                "test".to_string(),
            )]),
            ports: vec![5432],
            ready: Some(ReadyProbe {
                tcp: Some(5432),
                ..Default::default()
            }),
            ..Default::default()
        };
        let pod = build_service_pod("run-1", "db", 1, "ns", &svc);
        let meta = &pod.metadata;
        assert_eq!(meta.namespace.as_deref(), Some("ns"));
        let labels = meta.labels.as_ref().unwrap();
        assert_eq!(
            labels.get("scarab.io/run").map(String::as_str),
            Some("run-1")
        );
        assert_eq!(
            labels.get("scarab.io/service").map(String::as_str),
            Some("db")
        );

        let ps = pod.spec.unwrap();
        // Single standalone container (NOT an init/sidecar).
        assert_eq!(ps.containers.len(), 1);
        assert!(ps.init_containers.is_none());
        let c = &ps.containers[0];
        assert_eq!(c.image.as_deref(), Some("postgres:16"));
        // readinessProbe (not startupProbe) gates the Service endpoint.
        let tcp = c
            .readiness_probe
            .as_ref()
            .expect("readiness probe")
            .tcp_socket
            .as_ref()
            .unwrap();
        assert_eq!(tcp.port, IntOrString::Int(5432));
        // Restricted baseline (ADR-0039).
        let sc = c.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.privileged, Some(false));
        assert_eq!(
            sc.capabilities.as_ref().unwrap().drop,
            Some(vec!["ALL".to_string()])
        );
    }

    // ADR-0058: the k8s Service is named for the declared service (cluster DNS
    // `<name>:<port>`) and selects the service Pod by its labels.
    #[test]
    fn shared_service_object_gives_dns_name_and_selects_the_pod() {
        let svc = build_service("run-1", "db", "ns", &[5432]);
        assert_eq!(
            svc.metadata.name.as_deref(),
            Some("db"),
            "DNS name = service name"
        );
        let sp = svc.spec.unwrap();
        let sel = sp.selector.unwrap();
        assert_eq!(sel.get("scarab.io/service").map(String::as_str), Some("db"));
        assert_eq!(sel.get("scarab.io/run").map(String::as_str), Some("run-1"));
        let port = &sp.ports.unwrap()[0];
        assert_eq!(port.port, 5432);
        assert_eq!(port.target_port, Some(IntOrString::Int(5432)));
    }

    // ADR-0058: the NetworkPolicy targets the service Pod and admits ingress ONLY
    // from same-run Pods carrying the service's opt-in label — the least-privilege
    // hole `uses:` scopes. A Pod that opts into nothing is denied.
    #[test]
    fn shared_service_network_policy_admits_only_opt_in_pods() {
        let np = build_network_policy("run-1", "db", 1, "ns", &[5432]);
        let spec = np.spec.unwrap();
        // Target = the service Pod.
        let target = spec.pod_selector.unwrap().match_labels.unwrap();
        assert_eq!(
            target.get("scarab.io/service").map(String::as_str),
            Some("db")
        );
        assert_eq!(
            spec.policy_types.as_deref(),
            Some(&["Ingress".to_string()][..])
        );
        // Ingress source peer = same-run Pods with the db opt-in label.
        let rule = &spec.ingress.unwrap()[0];
        let peer_sel = rule.from.as_ref().unwrap()[0]
            .pod_selector
            .as_ref()
            .unwrap()
            .match_labels
            .as_ref()
            .unwrap();
        assert_eq!(
            peer_sel.get("scarab.io/run").map(String::as_str),
            Some("run-1")
        );
        assert_eq!(
            peer_sel.get("scarab.io/uses.db").map(String::as_str),
            Some("true"),
            "only Pods opted into `db` are admitted"
        );
        assert_eq!(
            rule.ports.as_ref().unwrap()[0].port,
            Some(IntOrString::Int(5432))
        );
    }

    // ADR-0058 (Rerun collision fix): a shared service's Pod / NetworkPolicy name
    // is Take-scoped (`{run, name, take}`), so a Rerun's fresh Take never reuses
    // the prior (still-terminating) Take's name in this single-namespace executor.
    // Distinct Takes -> distinct names; same Take -> stable name (launch re-attach);
    // the name stays DNS-1123-safe and ≤63 chars even for a long service name and
    // a large Take.
    #[test]
    fn service_resource_name_is_take_scoped_and_dns_safe() {
        // Same {run, name} but different Take must NOT collide.
        let t1 = service_resource_name("run-1", "postgres", 1);
        let t2 = service_resource_name("run-1", "postgres", 2);
        assert_ne!(t1, t2, "a Rerun's Take must get a distinct resource name");

        // Same {run, name, take} is stable (idempotent launch re-attaches).
        assert_eq!(t1, service_resource_name("run-1", "postgres", 1));

        // The Pod and NetworkPolicy builders agree on the Take-scoped name so
        // teardown-by-handle targets the right instance.
        let pod = build_service_pod("run-1", "postgres", 2, "ns", &Default::default());
        let np = build_network_policy("run-1", "postgres", 2, "ns", &[5432]);
        assert_eq!(pod.metadata.name.as_deref(), Some(t2.as_str()));
        assert_eq!(np.metadata.name.as_deref(), Some(t2.as_str()));

        // DNS-1123 label safety + ≤63 for a pathological name and a huge Take.
        let long = "a-really-long-service-name-that-exceeds-the-slug-budget-considerably";
        let n = service_resource_name("some-run-id", long, i64::MAX);
        assert!(
            n.len() <= 63,
            "name {n:?} exceeds the 63-char DNS label limit"
        );
        assert!(
            n.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "name {n:?} is not DNS-1123-label-safe"
        );
        assert!(
            !n.starts_with('-') && !n.ends_with('-'),
            "name {n:?} has a dangling dash"
        );
        // Even when the readable suffix is clipped, folding the Take into the hash
        // keeps different Takes distinct.
        assert_ne!(n, service_resource_name("some-run-id", long, i64::MAX - 1));
    }

    // ADR-0058: an opt-in step's Pod carries the per-service `uses` label so the
    // service NetworkPolicy admits it; a step that opts into nothing does not.
    #[test]
    fn step_pod_carries_uses_opt_in_labels() {
        let mut spec = busybox();
        spec.uses = vec!["db".to_string()];
        let labels = pod_for(&spec).metadata.labels.unwrap();
        assert_eq!(
            labels.get("scarab.io/uses.db").map(String::as_str),
            Some("true")
        );

        let plain = busybox();
        let plain_labels = pod_for(&plain).metadata.labels.unwrap();
        assert!(!plain_labels
            .keys()
            .any(|k| k.starts_with("scarab.io/uses.")));
    }

    #[test]
    fn pod_name_is_deterministic_per_fence() {
        let a = step_with_attempt("run-1", "build", "a1");
        // Same fence -> same name (this is what lets launch re-attach).
        assert_eq!(
            pod_name(&a),
            pod_name(&step_with_attempt("run-1", "build", "a1"))
        );
        // Different attempt -> different name.
        assert_ne!(
            pod_name(&a),
            pod_name(&step_with_attempt("run-1", "build", "a2"))
        );
        // Different step -> different name.
        assert_ne!(
            pod_name(&a),
            pod_name(&step_with_attempt("run-1", "test", "a1"))
        );

        let name = pod_name(&a);
        assert!(name.starts_with("scarab-"));
        assert!(name.len() <= 63, "name must be a valid DNS-1123 label");
        assert!(
            name.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "name {name} must be DNS-1123-safe"
        );
    }

    #[test]
    fn pod_name_sanitizes_messy_ids() {
        let s = step_with_attempt("Run/With CAPS", "step_under.score", "att#1");
        let name = pod_name(&s);
        assert!(name.starts_with("scarab-"));
        assert!(name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
        assert!(!name.contains("--"));
    }

    #[test]
    fn build_pod_sets_image_command_restart_policy_and_fence_env() {
        let step = step_with_attempt("run-1", "build", "a1");
        let pod = build_pod(
            "scarab-build-a1-deadbeef",
            "scarab-run-1",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );

        let spec = pod.spec.unwrap();
        assert_eq!(spec.restart_policy.as_deref(), Some("Never"));
        let c = &spec.containers[0];
        assert_eq!(c.image.as_deref(), Some("busybox:latest"));
        assert_eq!(
            c.command.as_ref().unwrap(),
            &vec!["echo".to_string(), "hi".to_string()]
        );

        let env = c.env.as_ref().unwrap();
        let get = |k: &str| {
            env.iter()
                .find(|e| e.name == k)
                .and_then(|e| e.value.clone())
        };
        assert_eq!(get("FOO").as_deref(), Some("bar")); // spec env preserved
        assert_eq!(get("SCARAB_RUN").as_deref(), Some("run-1")); // fence injected
        assert_eq!(get("SCARAB_STEP").as_deref(), Some("build"));
        assert_eq!(get("SCARAB_ATTEMPT").as_deref(), Some("a1"));

        assert_eq!(
            pod.metadata
                .labels
                .as_ref()
                .unwrap()
                .get("app.kubernetes.io/managed-by")
                .map(String::as_str),
            Some("scarab")
        );
    }

    #[test]
    fn build_pod_without_egress_has_no_results_volume_or_sidecar() {
        let step = step_with_attempt("run-1", "build", "a1");
        let pod = build_pod(
            "scarab-x",
            "scarab-run-1",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let spec = pod.spec.unwrap();
        assert!(spec.volumes.is_none(), "no shared volume without egress");
        assert!(spec.init_containers.is_none(), "no sidecar without egress");
        let env = spec.containers[0].env.as_ref().unwrap();
        assert!(
            !env.iter().any(|e| e.name == "SCARAB_RESULTS"),
            "no results env"
        );
    }

    #[test]
    fn build_pod_with_egress_wires_shared_volume_and_a_native_sidecar() {
        let egress = ResultsEgress {
            base_url: "http://scarab-server".into(),
            token_secret: b"secret".to_vec(),
            sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
        };
        let step = step_with_attempt("run-1", "build", "a1");
        let pod = build_pod(
            "scarab-x",
            "scarab-run-1",
            &step,
            &busybox(),
            Some(&egress),
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let spec = pod.spec.unwrap();

        // Shared results emptyDir.
        let vol = spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == RESULTS_VOLUME)
            .unwrap();
        assert!(vol.empty_dir.is_some());

        // Step container: mounts the volume and knows where to write.
        let stepc = spec.containers.iter().find(|c| c.name == "step").unwrap();
        assert!(stepc
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .any(|m| m.name == RESULTS_VOLUME && m.mount_path == RESULTS_MOUNT_PATH));
        let senv = |c: &Container, k: &str| {
            c.env
                .as_ref()
                .unwrap()
                .iter()
                .find(|e| e.name == k)
                .and_then(|e| e.value.clone())
        };
        assert_eq!(
            senv(stepc, "SCARAB_RESULTS").as_deref(),
            Some(RESULTS_MOUNT_PATH)
        );

        // Native sidecar: initContainer, restartPolicy Always, fence token + URL,
        // read-only view of the results.
        let side = spec
            .init_containers
            .as_ref()
            .unwrap()
            .iter()
            .find(|c| c.name == "scarab-results-egress")
            .unwrap();
        assert_eq!(
            side.restart_policy.as_deref(),
            Some("Always"),
            "native sidecar"
        );
        assert_eq!(side.image.as_deref(), Some("ghcr.io/acme/scarab-sidecar:1"));
        assert_eq!(
            senv(side, "SCARAB_RESULTS_URL").as_deref(),
            Some("http://scarab-server/v1/runs/run-1/steps/build/results")
        );
        // Token is HMAC over the fence — matches what the server verifies.
        let expected = scarab_forge_github::sign_hex(b"secret", b"run-1:build:a1");
        assert_eq!(senv(side, "SCARAB_RESULTS_TOKEN"), Some(expected));
        assert_eq!(
            side.volume_mounts.as_ref().unwrap()[0].read_only,
            Some(true),
            "sidecar reads results read-only"
        );
    }

    /// An invoked library's Step (`amd64/image`) and a matrix Step
    /// (`test[os=linux,arch=arm64]`) each reach the ingest route as ONE path
    /// segment, and the token still signs the raw id, as the server checks
    /// it after `Path` decodes the segment. A raw `/` added a segment, the
    /// POST matched no route, and the web UI fallback answered 200, so the
    /// sidecar logged "results posted" and nothing was stored.
    #[test]
    fn the_results_url_carries_a_step_id_as_one_encoded_segment() {
        let egress = ResultsEgress {
            base_url: "http://scarab-server/".into(),
            token_secret: b"secret".to_vec(),
            sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
        };
        for (step_id, url) in [
            (
                "amd64/image",
                "http://scarab-server/v1/runs/run-1/steps/amd64%2Fimage/results",
            ),
            (
                "test[os=linux,arch=arm64]",
                "http://scarab-server/v1/runs/run-1/steps/\
                 test%5Bos%3Dlinux%2Carch%3Darm64%5D/results",
            ),
        ] {
            let step = step_with_attempt("run-1", step_id, "a1");
            let pod = build_pod(
                "scarab-x",
                "scarab-run-1",
                &step,
                &busybox(),
                Some(&egress),
                DEFAULT_STEP_TIMEOUT_SECS,
                false,
                None,
            );
            let spec = pod.spec.unwrap();
            let side = spec
                .init_containers
                .as_ref()
                .unwrap()
                .iter()
                .find(|c| c.name == RESULTS_EGRESS_CONTAINER)
                .unwrap();
            let env = |k: &str| {
                side.env
                    .as_ref()
                    .unwrap()
                    .iter()
                    .find(|e| e.name == k)
                    .and_then(|e| e.value.clone())
            };
            assert_eq!(env("SCARAB_RESULTS_URL").as_deref(), Some(url));
            let message = format!("run-1:{step_id}:a1");
            assert_eq!(
                env("SCARAB_RESULTS_TOKEN"),
                Some(scarab_forge_github::sign_hex(b"secret", message.as_bytes()))
            );
        }
    }

    /// A step with a key: the results URL names the step by its key, and the
    /// token still signs the authored id the server resolves the key to.
    #[test]
    fn the_results_url_carries_the_step_key() {
        let egress = ResultsEgress {
            base_url: "http://scarab-server".into(),
            token_secret: b"secret".to_vec(),
            sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
        };
        let mut step = step_with_attempt("run-1", "amd64/image", "a1");
        step.key = Some("k3ycqx7m2abz".into());
        let pod = build_pod(
            "scarab-x",
            "scarab-run-1",
            &step,
            &busybox(),
            Some(&egress),
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let spec = pod.spec.unwrap();
        let side = spec
            .init_containers
            .as_ref()
            .unwrap()
            .iter()
            .find(|c| c.name == RESULTS_EGRESS_CONTAINER)
            .unwrap();
        let env = |k: &str| {
            side.env
                .as_ref()
                .unwrap()
                .iter()
                .find(|e| e.name == k)
                .and_then(|e| e.value.clone())
        };
        assert_eq!(
            env("SCARAB_RESULTS_URL").as_deref(),
            Some("http://scarab-server/v1/runs/run-1/steps/k3ycqx7m2abz/results")
        );
        assert_eq!(
            env("SCARAB_RESULTS_TOKEN"),
            Some(scarab_forge_github::sign_hex(
                b"secret",
                b"run-1:amd64/image:a1"
            ))
        );
    }

    /// Kubernetes rewrites `$(VAR)` and `$$` in a container's `command`,
    /// `args`, `env[].value` and exec-probe command before the program runs.
    /// Scarab renders `${{ }}` once at launch, so whatever reaches the Pod must
    /// arrive as rendered: a `$(DEPLOY_TOKEN)` in a dispatch parameter must not
    /// become the secret, and an author's `$$` must not become `$`. Every `$`
    /// is written as `$$`, which Kubernetes reduces back to one.
    #[test]
    fn dollar_signs_reach_every_container_as_rendered() {
        let svc = scarab_pipeline::ServiceSpec {
            image: "postgres:16".into(),
            command: vec!["run$(SECRET)".into()],
            args: vec!["--x=$$".into()],
            env: [("PGPASS".to_string(), "$(SECRET)".to_string())].into(),
            ready: Some(scarab_pipeline::ReadyProbe {
                exec: vec!["check".into(), "$(SECRET)".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut spec = busybox();
        spec.command = vec!["sh".into(), "x$(SECRET)y$$z".into()];
        spec.env = vec![("PLAIN".into(), "$(SECRET)".into())];
        spec.services = vec![svc.clone()];
        let step = step_with_attempt("run-1", "s", "a1");
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let ps = pod.spec.as_ref().unwrap();
        let main = &ps.containers[0];
        assert_eq!(
            main.command.as_ref().unwrap(),
            &vec!["sh".to_string(), "x$$(SECRET)y$$$$z".to_string()]
        );
        let env = main.env.as_ref().unwrap();
        let plain = env.iter().find(|e| e.name == "PLAIN").unwrap();
        assert_eq!(plain.value.as_deref(), Some("$$(SECRET)"));

        // The service sidecar (an init container) and the standalone service
        // Pod are built from the same author text and get the same treatment.
        let sidecar = &ps.init_containers.as_ref().unwrap()[0];
        let service_pod = build_service_pod("run-1", "db", 1, "ns", &svc);
        let standalone = &service_pod.spec.as_ref().unwrap().containers[0];
        for (c, probe) in [
            (sidecar, sidecar.startup_probe.as_ref()),
            (standalone, standalone.readiness_probe.as_ref()),
        ] {
            assert_eq!(
                c.command.as_ref().unwrap(),
                &vec!["run$$(SECRET)".to_string()]
            );
            assert_eq!(c.args.as_ref().unwrap(), &vec!["--x=$$$$".to_string()]);
            assert_eq!(
                c.env.as_ref().unwrap()[0].value.as_deref(),
                Some("$$(SECRET)")
            );
            let exec = probe.unwrap().exec.as_ref().unwrap();
            assert_eq!(
                exec.command.as_ref().unwrap(),
                &vec!["check".to_string(), "$$(SECRET)".to_string()]
            );
        }
    }

    /// No Pod Scarab builds mounts the namespace ServiceAccount's API token
    /// (git-bug b29cb9b). The Step runs author and PR code; with the token
    /// mounted it could read `/var/run/secrets/kubernetes.io/serviceaccount/token`
    /// and send it out. None of Scarab's own containers in these Pods calls the
    /// Kubernetes API: the results sidecar carries a fence-scoped results token,
    /// the workspace fetcher and drain read a minted token from a Secret volume.
    /// Checked on the fullest Step Pod (results sidecar, workspace fetcher and
    /// drain, a sidecar service), a shared service Pod and a debug Pod.
    #[test]
    fn no_pod_scarab_builds_mounts_the_service_account_token() {
        let egress = ResultsEgress {
            base_url: "http://scarab-server".into(),
            token_secret: b"secret".to_vec(),
            sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
        };
        let svc = scarab_pipeline::ServiceSpec {
            image: "postgres:16".into(),
            ..Default::default()
        };
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-a".into()];
        spec.services = vec![svc.clone()];
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let step_pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            Some(&egress),
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let service_pod = build_service_pod("run-1", "db", 1, "ns", &svc);
        let debug_pod = build_debug_pod(
            "scarab-debug-x",
            "ns",
            &step,
            "busybox",
            None,
            300,
            vec![],
            vec![workspace_token_volume("scarab-debug-x")],
        );
        for (what, pod) in [
            ("step", &step_pod),
            ("service", &service_pod),
            ("debug", &debug_pod),
        ] {
            let ps = pod.spec.as_ref().unwrap();
            assert_eq!(
                ps.automount_service_account_token,
                Some(false),
                "{what} Pod mounts the ServiceAccount token"
            );
        }
    }

    /// git-bug e8b5967: a cluster that enforces a require-resource-limits
    /// policy (Kyverno's checks `requests.cpu`, `requests.memory` and
    /// `limits.memory` on every container and init container) refused the
    /// checkout Pod, because the containers Scarab adds carried no resources.
    /// Every container Scarab adds must set all three, on the fullest Step
    /// Pod (results sidecar, workspace fetcher, workspace egress helper), on
    /// the checkout shape (workspace, no inputs) and on a debug Pod's
    /// workspace fetcher. The debug shell gets the step container's
    /// resources: with the step's own cpu and the operator's default memory it
    /// passes too, and with neither set it carries none (the step container's
    /// behaviour). Sidecar services are the author's containers and are not
    /// checked here.
    #[test]
    fn every_container_scarab_adds_sets_requests_and_a_memory_limit() {
        let egress = ResultsEgress {
            base_url: "http://scarab-server".into(),
            token_secret: b"secret".to_vec(),
            sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
        };
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let mut full = busybox();
        full.workspace_inputs = vec!["tree-a".into()];
        full.services = vec![scarab_pipeline::ServiceSpec {
            image: "postgres:16".into(),
            ..Default::default()
        }];
        let checkout = busybox();
        let pod_for = |spec: &StepSpec| {
            build_pod(
                "scarab-x",
                "ns",
                &step,
                spec,
                Some(&egress),
                DEFAULT_STEP_TIMEOUT_SECS,
                true,
                Some(&fetch),
            )
        };
        let ws_mount = VolumeMount {
            name: WORKSPACE_VOLUME.to_string(),
            mount_path: WORKSPACE_MOUNT_PATH.to_string(),
            ..Default::default()
        };
        // The step sets cpu, the operator's default resources set memory.
        let shell_resources = step_container_resources(
            &scarab_pipeline::Resources {
                cpu_millis: Some(500),
                memory_mib: None,
            },
            &scarab_pipeline::Resources {
                cpu_millis: Some(250),
                memory_mib: Some(1024),
            },
        );
        let debug_pod = build_debug_pod(
            "scarab-debug-x",
            "ns",
            &step,
            "busybox",
            shell_resources.clone(),
            300,
            vec![workspace_fetch_container(
                "scarab-debug-x",
                &fetch,
                &["tree-a".to_string()],
                &[],
                None,
                &ws_mount,
                DEFAULT_STEP_TIMEOUT_SECS,
            )],
            vec![workspace_token_volume("scarab-debug-x")],
        );
        for (what, pod, expected) in [
            (
                "full step",
                pod_for(&full),
                vec![
                    RESULTS_EGRESS_CONTAINER,
                    WORKSPACE_INIT_CONTAINER,
                    WORKSPACE_EGRESS_CONTAINER,
                ],
            ),
            (
                "checkout",
                pod_for(&checkout),
                vec![RESULTS_EGRESS_CONTAINER, WORKSPACE_EGRESS_CONTAINER],
            ),
            ("debug", debug_pod, vec![WORKSPACE_INIT_CONTAINER]),
        ] {
            let ps = pod.spec.as_ref().unwrap();
            let scarab_added: Vec<&Container> = ps
                .init_containers
                .as_ref()
                .unwrap()
                .iter()
                .filter(|c| !c.name.starts_with(SERVICE_CONTAINER_PREFIX))
                .collect();
            let names: Vec<&str> = scarab_added.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names, expected, "{what}: the containers Scarab adds");
            // The debug Pod's own containers (the shell) are checked too.
            let debug_containers = (what == "debug").then_some(&ps.containers);
            for c in scarab_added
                .into_iter()
                .chain(debug_containers.into_iter().flatten())
            {
                let res = c
                    .resources
                    .as_ref()
                    .unwrap_or_else(|| panic!("{what}/{}: no resources", c.name));
                let requests = res.requests.as_ref().unwrap();
                let limits = res.limits.as_ref().unwrap();
                for (field, value) in [
                    ("requests.cpu", requests.get("cpu")),
                    ("requests.memory", requests.get("memory")),
                    ("limits.memory", limits.get("memory")),
                ] {
                    assert!(value.is_some(), "{what}/{}: {field} unset", c.name);
                }
            }
        }

        let shell = |resources: Option<ResourceRequirements>| {
            build_debug_pod(
                "scarab-debug-x",
                "ns",
                &step,
                "busybox",
                resources,
                300,
                vec![],
                vec![],
            )
            .spec
            .unwrap()
            .containers
            .remove(0)
            .resources
        };
        let configured = shell(shell_resources).unwrap();
        let requests = configured.requests.unwrap();
        assert_eq!(requests.get("cpu"), Some(&Quantity("500m".into())));
        assert_eq!(requests.get("memory"), Some(&Quantity("1024Mi".into())));
        let unset = step_container_resources(
            &scarab_pipeline::Resources::default(),
            &scarab_pipeline::Resources::default(),
        );
        assert_eq!(
            shell(unset),
            None,
            "nothing set: the shell has no resources"
        );
    }

    /// The ADR-0061 workspace service, as a Step Pod is told about it.
    fn sample_fetch() -> WorkspaceFetch {
        WorkspaceFetch {
            url: "http://scarab-workspace".into(),
            token_secret: b"ws-secret".to_vec(),
            fetcher_image: "ghcr.io/acme/scarab-wsfetch:test".into(),
            helper_resources: scarab_pipeline::Resources::default(),
            cache_home: None,
        }
    }

    fn sandbox_config() -> scarab_engine::SandboxConfig {
        scarab_engine::SandboxConfig {
            sandbox: scarab_pipeline::Sandbox::RootlessBuildkit,
            org: "acme".into(),
            library: "ab".repeat(32),
        }
    }

    /// ADR-0018 (amendment of 2026-11-12): a `rootless-buildkit` sandbox
    /// gives the Step the Pod shape rootless BuildKit needs (uid 1000, not root,
    /// not privileged, seccomp and AppArmor unconfined) and runs the Step's
    /// own image and command, with its own env.
    #[test]
    fn a_sandboxed_step_gets_the_rootless_buildkit_pod_shape() {
        let step = step_with_attempt("run-1", "image/image", "a1");
        let mut spec = busybox();
        spec.image = "moby/buildkit:rootless@sha256:abc".into();
        spec.command = vec!["/bin/sh".into(), "-c".into(), "exit 0".into()];
        spec.sandbox = Some(sandbox_config());
        let pod = build_pod(
            "scarab-image-a1",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&sample_fetch()),
        );
        let c = &pod.spec.as_ref().unwrap().containers[0];
        assert_eq!(
            c.image.as_deref(),
            Some("moby/buildkit:rootless@sha256:abc")
        );
        let sc = c.security_context.as_ref().unwrap();
        assert_eq!(sc.privileged, Some(false));
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.run_as_user, Some(1000));
        assert_eq!(sc.allow_privilege_escalation, Some(true));
        assert_eq!(
            sc.seccomp_profile.as_ref().map(|p| p.type_.as_str()),
            Some("Unconfined")
        );
        assert!(sc.capabilities.is_none(), "{sc:?}");
        assert_eq!(
            pod.metadata
                .annotations
                .as_ref()
                .unwrap()
                .get(&format!(
                    "container.apparmor.security.beta.kubernetes.io/{STEP_CONTAINER}"
                ))
                .map(String::as_str),
            Some("unconfined")
        );
        // The Step's own env reaches it: a library's env, which the
        // compiler holds to `SCARAB_<NAME>` names for templated values.
        assert!(c.env.as_ref().unwrap().iter().any(|e| e.name == "FOO"));

        // Without the sandbox: the restricted baseline, no annotation.
        spec.sandbox = None;
        let pod = build_pod(
            "scarab-image-a1",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&sample_fetch()),
        );
        let sc = pod.spec.as_ref().unwrap().containers[0]
            .security_context
            .clone()
            .unwrap();
        assert_eq!(
            sc.seccomp_profile.map(|p| p.type_),
            Some("RuntimeDefault".to_string())
        );
        assert!(pod
            .metadata
            .annotations
            .as_ref()
            .is_none_or(|a| a.keys().all(|k| !k.contains("apparmor"))));
    }

    /// A stored sandboxed spec that also carries an ADR-0039 grant is
    /// refused at launch rather than merged into the sandbox's Pod shape,
    /// and so is one that names a secret (git-bug df660b6: it would sit
    /// beside the registry credential).
    #[test]
    fn a_sandbox_with_a_grant_is_refused_at_launch() {
        let mut spec = busybox();
        spec.sandbox = Some(sandbox_config());
        assert_eq!(sandbox_is_launchable(&spec), Ok(()));
        let grants: [fn(&mut StepSpec); 4] = [
            |s| s.run_as_root = true,
            |s| s.run_as_user = Some(1000),
            |s| s.privileged = true,
            |s| s.add_capabilities = vec!["NET_ADMIN".into()],
        ];
        for grant in grants {
            let mut s = spec.clone();
            grant(&mut s);
            assert!(sandbox_is_launchable(&s)
                .unwrap_err()
                .contains("cannot be combined"));
        }
        let mut with_secret = spec.clone();
        with_secret.secrets = vec![scarab_pipeline::SecretRef::file("NPM_TOKEN")];
        assert!(sandbox_is_launchable(&with_secret)
            .unwrap_err()
            .contains("secrets"));
        assert_eq!(sandbox_is_launchable(&busybox()), Ok(()));
    }

    /// ADR-0018 (amendment of 2026-11-12): a `registry_auth` Step's
    /// credential is a file on a read-only Secret volume at
    /// /scarab/registry with `DOCKER_CONFIG` pointing there; no env value
    /// carries it. With nothing resolved there is no mount.
    #[test]
    fn a_registry_auth_step_gets_the_credential_as_a_file_never_env() {
        let step = step_with_attempt("run-1", "image/image", "a1");
        let mut spec = busybox();
        spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
            owner: "acme".into(),
            name: "web".into(),
            registry_auth_json: Some(r#"{"auths":{"registry.corp":{"auth":"c2VrcmV0"}}}"#.into()),
            ..Default::default()
        });
        let pod = build_pod(
            "scarab-image-a1",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let c = &pod.spec.as_ref().unwrap().containers[0];
        let env = c.env.as_ref().unwrap();
        assert_eq!(
            env.iter()
                .find(|e| e.name == "DOCKER_CONFIG")
                .and_then(|e| e.value.clone()),
            Some(REGISTRY_AUTH_MOUNT_PATH.to_string())
        );
        assert!(
            env.iter().all(|e| e
                .value
                .as_deref()
                .is_none_or(|v| !v.contains("c2VrcmV0") && !v.contains("auths"))
                && e.value_from.is_none()),
            "no env carries the credential: {env:?}"
        );
        let m = c
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == REGISTRY_AUTH_VOLUME)
            .unwrap();
        assert_eq!(m.mount_path, REGISTRY_AUTH_MOUNT_PATH);
        assert_eq!(m.read_only, Some(true));
        let v = pod
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == REGISTRY_AUTH_VOLUME)
            .unwrap();
        assert_eq!(
            v.secret.as_ref().unwrap().secret_name.as_deref(),
            Some("scarab-image-a1-v-registry")
        );
        assert_eq!(
            step_registry_dockerconfig(&spec).as_deref(),
            Some(r#"{"auths":{"registry.corp":{"auth":"c2VrcmV0"}}}"#)
        );
        // Without the sandbox the Step keeps the restricted baseline.
        assert_eq!(c.image.as_deref(), Some("busybox:latest"));
        assert_eq!(
            c.security_context
                .as_ref()
                .unwrap()
                .seccomp_profile
                .as_ref()
                .map(|p| p.type_.as_str()),
            Some("RuntimeDefault")
        );

        // Locked out, or nothing resolved: no mount and no DOCKER_CONFIG.
        spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
            owner: "acme".into(),
            name: "web".into(),
            locked_out: true,
            ..Default::default()
        });
        let pod = build_pod(
            "scarab-image-a1",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let c = &pod.spec.as_ref().unwrap().containers[0];
        assert!(c
            .env
            .as_ref()
            .unwrap()
            .iter()
            .all(|e| e.name != "DOCKER_CONFIG"));
        assert!(c
            .volume_mounts
            .as_ref()
            .is_none_or(|m| m.iter().all(|m| m.name != REGISTRY_AUTH_VOLUME)));
        assert_eq!(step_registry_dockerconfig(&spec), None);

        // The forge-derived credential becomes a dockerconfigjson naming only
        // its registry; a scoped REGISTRY_AUTH secret takes precedence,
        // verbatim.
        let derived = scarab_engine::RegistryCredential {
            registry: "registry.example".into(),
            username: "x-access-token".into(),
            token: "sekret-registry-token".into(),
        };
        spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
            owner: "acme".into(),
            name: "web".into(),
            derived_auth: Some(derived.clone()),
            ..Default::default()
        });
        let json = step_registry_dockerconfig(&spec).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(parsed["auths"]["registry.example"]["auth"].is_string());
        assert_eq!(parsed["auths"].as_object().unwrap().len(), 1);
        let pod = build_pod(
            "scarab-image-a1",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        assert!(pod.spec.as_ref().unwrap().containers[0]
            .env
            .as_ref()
            .unwrap()
            .iter()
            .all(|e| e.value.as_deref() != Some("sekret-registry-token")));
        spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
            owner: "acme".into(),
            name: "web".into(),
            registry_auth_json: Some("{\"auths\":{}}".into()),
            derived_auth: Some(derived),
            ..Default::default()
        });
        assert_eq!(
            step_registry_dockerconfig(&spec).as_deref(),
            Some("{\"auths\":{}}")
        );
    }

    /// The build Step `libs/build.yaml` makes for an invoke `image` with the
    /// default `platforms` (`native`).
    #[cfg(unix)]
    const BUILD_STEP: &str = "image/build[arch=native]";

    /// A `given` value the build harness removes from the env instead of
    /// setting.
    #[cfg(unix)]
    const UNSET: &str = "\u{0}unset";

    /// The `/bin/sh -c` script of `libs/build.yaml`'s Step `image/<id>`
    /// (`build[arch=native]` or `push`), as the compiler hands it to the
    /// executor. The scripts are the same for every `platforms`: the
    /// platform reaches a build Step through its env.
    #[cfg(unix)]
    fn build_library_script(id: &str) -> String {
        let command = build_library_step(id).command;
        assert_eq!(command.len(), 3, "{command:?}");
        assert!(
            command[0].ends_with("/sh") && command[1] == "-c",
            "{command:?}"
        );
        command[2].clone()
    }

    /// The names of the env variables `libs/build.yaml`'s Step `image/<id>`
    /// sets, so a harness that sets them by hand can check it sets the
    /// names the library uses.
    #[cfg(unix)]
    fn build_library_env(id: &str) -> Vec<String> {
        build_library_step(id)
            .env
            .into_iter()
            .map(|(k, _)| k)
            .collect()
    }

    /// `libs/build.yaml`'s Step `image/<id>`, compiled for an invoke `image`
    /// of `registry.example/app:1`.
    #[cfg(unix)]
    fn build_library_step(id: &str) -> scarab_pipeline::StepSpec {
        let lib = include_str!("../../../libs/build.yaml");
        let ir = scarab_pipeline::compile_with_libraries(
            "steps:\n  - id: image\n    invoke: lib:thulasi-ram::scarab-ci::build\n    with: { image: registry.example/app:1 }\n",
            &scarab_pipeline::Libraries {
                installed: std::collections::BTreeMap::from([(
                    "thulasi-ram::scarab-ci::build".to_string(),
                    scarab_pipeline::InstalledLibrary {
                        content: lib.to_string(),
                        source: "github.com/thulasi-ram/scarab-ci//libs/build.yaml@1".into(),
                    },
                )]),
                ..Default::default()
            },
        )
        .unwrap();
        ir.steps
            .into_iter()
            .find(|s| s.id == format!("image/{id}"))
            .unwrap_or_else(|| panic!("no Step image/{id}"))
    }

    /// The build Step's script from `libs/build.yaml`, pointed at a temp
    /// workspace and a stub `buildctl-daemonless.sh` that records its args,
    /// one per line, in `called`. Returns the temp dir (workspace at
    /// `workspace/`, a `registry/` beside it standing in for a credential
    /// mount) and a runner giving `(exit code, reached buildctl)` for the
    /// given `SCARAB_BUILD_*` values; the ones not given are the library's
    /// defaults, with image `registry.example/app:1`.
    #[cfg(unix)]
    fn build_library_harness() -> (
        tempfile::TempDir,
        impl Fn(&[(&str, &str)]) -> (Option<i32>, bool),
    ) {
        let (tmp, run) = build_script_harness(false);
        (tmp, move |given: &[(&str, &str)]| {
            let (out, reached) = run(given);
            (out.status.code(), reached)
        })
    }

    /// The first 32 hex characters of the SHA-256 of a build Step's id: the
    /// key of the directory its image layout is written under, computed here
    /// rather than copied from the script.
    #[cfg(unix)]
    fn layout_key(step: &str) -> String {
        scarab_storage::sha256_hex(step.as_bytes())[..32].to_string()
    }

    /// Where the build Step `step` writes its layout, relative to the
    /// workspace: `.scarab-build/<key>/oci`.
    #[cfg(unix)]
    fn layout_rel(step: &str) -> String {
        format!(".scarab-build/{}/oci", layout_key(step))
    }

    /// [`build_library_harness`] with the whole process output. The stub
    /// `buildctl-daemonless.sh` copies `STUB_METADATA` (a file) to the path
    /// after `--metadata-file`, or links it there when `STUB_META_LINK` is
    /// set, and exits `STUB_EXIT` (0 by default). With `results`, the
    /// script's `/scarab/results` is `results/` in the temp dir, so it asks
    /// BuildKit for its metadata and extends it; without, the host has no
    /// `/scarab/results` and no metadata is asked for. `SCARAB_STEP` is
    /// [`BUILD_STEP`] and `SCARAB_BUILD_PLATFORM` is `native`, as the
    /// library renders them for that Step, unless a case gives another; a
    /// value of [`UNSET`] removes the variable.
    #[cfg(unix)]
    fn build_script_harness(
        results: bool,
    ) -> (
        tempfile::TempDir,
        impl Fn(&[(&str, &str)]) -> (std::process::Output, bool),
    ) {
        use std::os::unix::fs::PermissionsExt;

        let id = BUILD_STEP.trim_start_matches("image/");
        let script = build_library_script(id);
        let env = build_library_env(id);
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let ws = base.join("workspace");
        let outside = base.join("registry");
        for d in [&ws, &outside] {
            std::fs::create_dir(d).unwrap();
        }
        std::fs::write(ws.join("Dockerfile"), "FROM scratch\n").unwrap();
        std::fs::write(outside.join("config.json"), "{}").unwrap();
        std::fs::write(outside.join("Dockerfile"), "FROM scratch\n").unwrap();
        let record = base.join("called");
        let stub = base.join("buildctl-daemonless.sh");
        std::fs::write(
            &stub,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > '{}'
meta=
while [ $# -gt 0 ]; do
  [ "$1" != --metadata-file ] || meta=$2
  shift
done
if [ -n "$meta" ] && [ -n "${{STUB_METADATA-}}" ]; then
  if [ -n "${{STUB_META_LINK-}}" ]; then ln -s "$STUB_METADATA" "$meta"; else cp "$STUB_METADATA" "$meta"; fi
fi
exit "${{STUB_EXIT:-0}}"
"#,
                record.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        // `uname -m` reports STUB_UNAME (the node's architecture), or exits
        // STUB_UNAME_EXIT; each call is recorded in `uname-called`.
        let bin = base.join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(
            bin.join("uname"),
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n[ -z \"${{STUB_UNAME_EXIT-}}\" ] || exit \"$STUB_UNAME_EXIT\"\nprintf '%s\\n' \"${{STUB_UNAME-}}\"\n",
                base.join("uname-called").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(bin.join("uname"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let pinned = format!("root={WORKSPACE_MOUNT_PATH}\n");
        let buildctl = "/usr/bin/buildctl-daemonless.sh ";
        assert!(script.contains(&pinned) && script.contains(buildctl));
        assert!(script.contains("/scarab/results"));
        let mut script = script
            .replace(&pinned, &format!("root='{}'\n", ws.display()))
            .replace(buildctl, &format!("'{}' ", stub.display()));
        if results {
            let dir = base.join("results");
            std::fs::create_dir(&dir).unwrap();
            script = script.replace("/scarab/results", &dir.display().to_string());
        }
        let uname_called = base.join("uname-called");
        let run = move |given: &[(&str, &str)]| {
            let _ = std::fs::remove_file(&record);
            let _ = std::fs::remove_file(uname_called.as_path());
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args(["-c", &script, "scarab-build"])
                .current_dir(&base)
                .env("PATH", &path);
            for name in [
                "STUB_METADATA",
                "STUB_META_LINK",
                "STUB_EXIT",
                "STUB_UNAME",
                "STUB_UNAME_EXIT",
            ] {
                cmd.env_remove(name);
            }
            for (name, value) in [
                ("SCARAB_BUILD_IMAGE", "registry.example/app:1"),
                ("SCARAB_BUILD_PUSH", "false"),
                ("SCARAB_BUILD_PLATFORM", "native"),
                ("SCARAB_BUILD_CONTEXT", "."),
                ("SCARAB_BUILD_DOCKERFILE", "Dockerfile"),
                ("SCARAB_BUILD_ARGS", ""),
                ("SCARAB_BUILD_CACHE", "none"),
                ("SCARAB_FORK_PR", "false"),
                ("SCARAB_STEP", BUILD_STEP),
            ] {
                assert!(
                    !name.starts_with("SCARAB_BUILD_") || env.iter().any(|e| e == name),
                    "the build Step sets no {name}: {env:?}"
                );
                cmd.env(name, value);
            }
            for (name, value) in given {
                if name.starts_with("SCARAB_BUILD_") {
                    assert!(
                        env.iter().any(|e| e == name),
                        "the build Step sets no {name}: {env:?}"
                    );
                }
                if *value == UNSET {
                    cmd.env_remove(name);
                } else {
                    cmd.env(name, value);
                }
            }
            let out = cmd.output().unwrap();
            (out, record.exists())
        };
        (tmp, run)
    }

    /// The library harness's runner for a context and a dockerfile.
    #[cfg(unix)]
    fn paths<'a>(
        run: &'a impl Fn(&[(&str, &str)]) -> (Option<i32>, bool),
    ) -> impl Fn(&str, &str) -> (Option<i32>, bool) + 'a {
        move |context, dockerfile| {
            run(&[
                ("SCARAB_BUILD_CONTEXT", context),
                ("SCARAB_BUILD_DOCKERFILE", dockerfile),
            ])
        }
    }

    /// The build library keeps PR #179's guard (git-bug df660b6): a context
    /// or Dockerfile that resolves outside the workspace exits 2 before
    /// buildctl runs, and so does a bad build argument; `.` and
    /// `Dockerfile` reach buildctl with each build argument as one
    /// `--opt build-arg:` value.
    #[cfg(unix)]
    #[test]
    fn the_build_library_script_refuses_symlinks_out_of_the_workspace() {
        use std::os::unix::fs::symlink;

        let (tmp, run) = build_library_harness();
        let base = tmp.path().canonicalize().unwrap();
        let ws = base.join("workspace");
        symlink(base.join("registry"), ws.join("ctx")).unwrap();
        std::fs::create_dir(ws.join("df")).unwrap();
        symlink(base.join("registry/config.json"), ws.join("df/Dockerfile")).unwrap();
        symlink("../registry", ws.join("rel")).unwrap();

        assert_eq!(
            run(&[("SCARAB_BUILD_ARGS", "A=1\nB=two words\n")]),
            (Some(0), true)
        );
        let called = std::fs::read_to_string(base.join("called")).unwrap();
        let called: Vec<&str> = called.lines().collect();
        assert_eq!(called[0], "build");
        for want in [
            "context=.",
            "dockerfile=.",
            "filename=Dockerfile",
            "build-arg:A=1",
            "build-arg:B=two words",
            "type=image,name=registry.example/app:1,push=false,oci-mediatypes=true",
        ] {
            assert!(called.contains(&want), "{want}: {called:?}");
        }
        let at = paths(&run);
        for (context, dockerfile) in [
            ("ctx", "config.json"),
            ("df", "Dockerfile"),
            ("rel", "config.json"),
            ("/abs", "Dockerfile"),
            ("..", "Dockerfile"),
        ] {
            assert_eq!(
                at(context, dockerfile),
                (Some(2), false),
                "{context}/{dockerfile}"
            );
        }
        for args in ["1A=x", "A", "A=1,push=true", "A-B=1"] {
            assert_eq!(
                run(&[("SCARAB_BUILD_ARGS", args)]),
                (Some(2), false),
                "{args:?}"
            );
        }
    }

    // Attack: a build argument built from text someone else writes adds `BUILDKIT_SYNTAX=<image>` (in any case, on its own line or after a newline inside a value), so BuildKit pulls and runs a frontend image of that text's choosing; or a value carries a control character. Safe outcome: exit 2, buildctl never runs; a plain argument whose name only contains BUILDKIT still builds.
    #[cfg(unix)]
    #[test]
    fn the_build_library_script_refuses_buildkit_build_args() {
        let (_tmp, run) = build_library_harness();
        for args in [
            "BUILDKIT_SYNTAX=docker.io/evil/frontend:1",
            "buildkit_syntax=docker.io/evil/frontend:1",
            "BuildKit_Syntax=docker.io/evil/frontend:1",
            "A=1\nBUILDKIT_SYNTAX=docker.io/evil/frontend:1\n",
            "A=release notes\nBUILDKIT_CONTEXT_KEEP_GIT_DIR=1",
            "BUILDKIT_=1",
            "A=1\tB=2",
            "A=1\rB=2",
        ] {
            assert_eq!(
                run(&[("SCARAB_BUILD_ARGS", args)]),
                (Some(2), false),
                "{args:?}"
            );
        }
        assert_eq!(
            run(&[("SCARAB_BUILD_ARGS", "MY_BUILDKIT_SYNTAX=1\nBUILDKIT=1\n")]),
            (Some(0), true)
        );
    }

    // Attack: reach the credential mount through a relative symlink chain, a symlinked parent directory, a symlink to an in-workspace directory whose Dockerfile links out, or a Dockerfile path through a symlinked directory. Safe outcome: exit 2, buildctl never runs.
    #[cfg(unix)]
    #[test]
    fn the_build_library_script_refuses_symlink_chains_and_symlinked_parents() {
        use std::os::unix::fs::symlink;

        let (tmp, run) = build_library_harness();
        let at = paths(&run);
        let ws = tmp.path().join("workspace");
        std::fs::create_dir(tmp.path().join("registry/sub")).unwrap();
        // a -> b -> ../registry, both relative.
        symlink("b", ws.join("a")).unwrap();
        symlink("../registry", ws.join("b")).unwrap();
        // inner -> real (inside); real/Dockerfile -> ../../registry/config.json.
        std::fs::create_dir(ws.join("real")).unwrap();
        symlink("../../registry/config.json", ws.join("real/Dockerfile")).unwrap();
        symlink("real", ws.join("inner")).unwrap();
        // deep/x -> ../../registry, then the path walks on through it.
        std::fs::create_dir(ws.join("deep")).unwrap();
        symlink("../../registry", ws.join("deep/x")).unwrap();

        for (context, dockerfile) in [
            ("a", "config.json"),
            ("a", "Dockerfile"),
            ("b/sub", "../Dockerfile"),
            ("deep/x/sub", "../config.json"),
            ("inner", "Dockerfile"),
            ("./inner/.", "Dockerfile"),
            (".", "b/Dockerfile"),
            (".", "deep/x/config.json"),
            ("deep", "x/Dockerfile"),
        ] {
            assert_eq!(
                at(context, dockerfile),
                (Some(2), false),
                "{context} / {dockerfile}"
            );
        }
        assert_eq!(at(".", "Dockerfile"), (Some(0), true));
    }

    // Attack: a symlink to a directory outside the workspace whose path only starts with the workspace's (`/workspace-evil`, `/workspace<newline>`: `$(realpath)` drops the trailing newline, so the context resolves to the root's own spelling). Safe outcome: exit 2, buildctl never runs.
    #[cfg(unix)]
    #[test]
    fn the_build_library_script_refuses_lookalike_workspace_roots() {
        use std::os::unix::fs::symlink;

        let (tmp, run) = build_library_harness();
        let at = paths(&run);
        let ws = tmp.path().join("workspace");
        for (link, name) in [("sib", "workspace-evil"), ("nl", "workspace\n")] {
            let dir = tmp.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("Dockerfile"), "FROM scratch\n").unwrap();
            symlink(format!("../{name}"), ws.join(link)).unwrap();
            assert_eq!(at(link, "Dockerfile"), (Some(2), false), "{link}");
        }
    }

    // Attack: a context or dockerfile the shell could expand or read as an option (`*` matching a symlink out, `-n`, `$(...)`, a name with spaces), so the script checks one path and buildctl gets another. Safe outcome: each is taken as a literal path; the ones that do not exist exit 2 and the literal directory builds.
    #[cfg(unix)]
    #[test]
    fn the_build_library_script_takes_paths_literally() {
        use std::os::unix::fs::symlink;

        let (tmp, run) = build_library_harness();
        let at = paths(&run);
        let ws = tmp.path().join("workspace");
        std::fs::create_dir(ws.join("only")).unwrap();
        symlink("../../registry", ws.join("only/evil")).unwrap();
        for (context, dockerfile) in [
            ("*", "Dockerfile"),
            ("only/*", "Dockerfile"),
            ("-n", "Dockerfile"),
            ("$(echo only/evil)", "Dockerfile"),
            ("`echo only/evil`", "Dockerfile"),
            (".", "only/*/Dockerfile"),
            (". only/evil", "Dockerfile"),
        ] {
            assert_eq!(
                at(context, dockerfile),
                (Some(2), false),
                "{context} / {dockerfile}"
            );
        }
        std::fs::create_dir(ws.join("a b")).unwrap();
        std::fs::write(ws.join("a b/-f"), "FROM scratch\n").unwrap();
        assert_eq!(at("a b", "-f"), (Some(0), true));
    }

    /// The build Step writes an image to push as an OCI layout at
    /// `.scarab-build/<key>/oci` in the workspace; a `.scarab-build` an
    /// earlier Step left as a symlink is removed first, never its target. A
    /// fork pull request's build (SCARAB_FORK_PR=true, which Scarab sets on
    /// every launch of the Step, or any value but `false`) writes no layout,
    /// whatever `push` says, removes nothing, and imports the layer cache
    /// without exporting it. An image not pushed stays in BuildKit and
    /// leaves the workspace as it was.
    #[cfg(unix)]
    #[test]
    fn the_build_step_writes_a_layout_only_for_a_push_and_never_for_a_fork() {
        use std::os::unix::fs::symlink;

        let (tmp, run) = build_library_harness();
        let base = tmp.path().canonicalize().unwrap();
        let ws = base.join("workspace");
        let called = || std::fs::read_to_string(base.join("called")).unwrap();
        let s3 = [
            ("SCARAB_BUILD_CACHE", "s3"),
            ("SCARAB_BUILD_CACHE_BUCKET", "acme-cache"),
            ("SCARAB_BUILD_CACHE_REGION", "ap-south-1"),
        ];
        let import = "type=s3,region=ap-south-1,bucket=acme-cache";
        let kept = "type=image,name=registry.example/app:1,push=false,oci-mediatypes=true";
        symlink(base.join("registry"), ws.join(".scarab-build")).unwrap();
        for fork in ["true", ""] {
            let mut given = vec![("SCARAB_FORK_PR", fork), ("SCARAB_BUILD_PUSH", "true")];
            given.extend(s3);
            assert_eq!(run(&given), (Some(0), true), "fork={fork:?}");
            let argv = called();
            let argv: Vec<&str> = argv.lines().collect();
            assert!(argv.contains(&kept), "fork={fork:?}: {argv:?}");
            assert!(argv.contains(&import), "fork={fork:?}: {argv:?}");
            assert!(
                !argv.contains(&"--export-cache"),
                "fork={fork:?} exports the cache: {argv:?}"
            );
            assert!(
                std::fs::symlink_metadata(ws.join(".scarab-build"))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "fork={fork:?}: a fork's build removes nothing"
            );
        }
        // Not a fork, pushing: the layout and the cache export.
        let mut given = vec![("SCARAB_BUILD_PUSH", "true")];
        given.extend(s3);
        assert_eq!(run(&given), (Some(0), true));
        let argv = called();
        let argv: Vec<&str> = argv.lines().collect();
        let layout = format!(
            "type=oci,dest={}/{},tar=false",
            ws.display(),
            layout_rel(BUILD_STEP)
        );
        assert!(argv.contains(&layout.as_str()), "{argv:?}");
        assert!(argv.contains(&"--export-cache"), "{argv:?}");
        assert!(
            !std::fs::symlink_metadata(ws.join(".scarab-build"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "the planted symlink is replaced by a directory"
        );
        assert!(ws
            .join(".scarab-build")
            .join(layout_key(BUILD_STEP))
            .is_dir());
        assert_eq!(
            std::fs::read_dir(base.join("registry"))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect::<std::collections::BTreeSet<_>>(),
            ["Dockerfile".to_string(), "config.json".to_string()].into(),
            "never its target"
        );
        assert!(
            !argv.iter().any(|a| a.starts_with("type=image")),
            "{argv:?}"
        );
        // Not pushing: no layout, and the earlier one is left alone.
        assert_eq!(run(&s3), (Some(0), true));
        assert!(called().lines().any(|a| a == kept));
        assert!(ws
            .join(".scarab-build")
            .join(layout_key(BUILD_STEP))
            .is_dir());
        // A registry cache is gone: it needs the push credential here.
        assert_eq!(run(&[("SCARAB_BUILD_CACHE", "registry")]), (Some(2), false));
    }

    /// The layout's directory is keyed by the hash of the build Step's id,
    /// so two builds a later Step joins write different paths; an invoke
    /// matrix's `[`, `=` and `,` in the id never reach BuildKit's `--output`
    /// value, where a `,` would start another option.
    #[cfg(unix)]
    #[test]
    fn the_layout_key_is_the_hash_of_the_step_id() {
        let (tmp, run) = build_library_harness();
        let base = tmp.path().canonicalize().unwrap();
        let ws = base.join("workspace");
        for step in [
            BUILD_STEP,
            "app[platform=linux/arm64,os=x]/image",
            "a/b/c/image",
            "app/build[arch=linux/amd64]",
            "app[x=1,y=2]/build[arch=linux/amd64]",
        ] {
            assert_eq!(
                run(&[("SCARAB_BUILD_PUSH", "true"), ("SCARAB_STEP", step)]),
                (Some(0), true),
                "{step}"
            );
            let argv = std::fs::read_to_string(base.join("called")).unwrap();
            let outputs: Vec<&str> = argv
                .lines()
                .filter(|a| a.starts_with("type=oci,"))
                .collect();
            let want = format!(
                "type=oci,dest={}/{},tar=false",
                ws.display(),
                layout_rel(step)
            );
            assert_eq!(outputs, [want.as_str()], "{step}");
            assert_eq!(outputs[0].matches(",dest=").count(), 1, "{step}");
            assert_eq!(outputs[0].matches(',').count(), 2, "{step}");
            assert!(
                ws.join(".scarab-build").join(layout_key(step)).is_dir(),
                "{step}"
            );
        }
    }

    /// A build Step replaces only its own key's directory: a layout another
    /// build left at its own key (one a later push Step joins) survives,
    /// and whatever was at this Step's key is replaced.
    #[cfg(unix)]
    #[test]
    fn a_build_step_removes_only_its_own_layout() {
        let (tmp, run) = build_library_harness();
        let ws = tmp.path().canonicalize().unwrap().join("workspace");
        let other = ws.join(layout_rel("app/build[arch=linux/arm64]"));
        let own = ws.join(layout_rel("app/build[arch=linux/amd64]"));
        for dir in [&other, &own] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(other.join("index.json"), "arm64").unwrap();
        std::fs::write(own.join("index.json"), "stale").unwrap();
        assert_eq!(
            run(&[
                ("SCARAB_BUILD_PUSH", "true"),
                ("SCARAB_STEP", "app/build[arch=linux/amd64]")
            ]),
            (Some(0), true)
        );
        assert_eq!(
            std::fs::read_to_string(other.join("index.json")).unwrap(),
            "arm64"
        );
        assert!(own.parent().unwrap().is_dir());
        assert!(
            !own.join("index.json").exists(),
            "the stale layout at this Step's key is removed"
        );
    }

    /// A `native` build (or one whose platform is empty or unset) keeps the
    /// S3 cache name it is given, for the import and the export, and
    /// BuildKit's default with none: the node's `uname -m` is not read and
    /// adds no suffix. A listed platform's cache name is in
    /// [`per_arch_cache_suffix_from_platform`].
    #[cfg(unix)]
    #[test]
    fn a_native_build_keeps_the_cache_name_as_given() {
        let (tmp, run) = build_script_harness(false);
        let base = tmp.path().canonicalize().unwrap();
        let base_ref = "type=s3,region=ap-south-1,bucket=acme-cache";
        for platform in ["native", "", UNSET] {
            for (name, want) in [("app", ",name=app"), ("", "")] {
                let (out, reached) = run(&[
                    ("SCARAB_BUILD_PLATFORM", platform),
                    ("SCARAB_BUILD_CACHE", "s3"),
                    ("SCARAB_BUILD_CACHE_BUCKET", "acme-cache"),
                    ("SCARAB_BUILD_CACHE_REGION", "ap-south-1"),
                    ("SCARAB_BUILD_CACHE_NAME", name),
                    ("STUB_UNAME", "aarch64"),
                ]);
                assert_eq!(
                    (out.status.code(), reached),
                    (Some(0), true),
                    "{platform:?} {name:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let argv = argv_of(&base).unwrap();
                let import = format!("{base_ref}{want}");
                let export = format!("{base_ref}{want},mode=max");
                for (flag, value) in [("--import-cache", &import), ("--export-cache", &export)] {
                    let at = argv
                        .iter()
                        .position(|a| a == flag)
                        .unwrap_or_else(|| panic!("{platform:?} {name:?}: no {flag} in {argv:?}"));
                    assert_eq!(&argv[at + 1], value, "{platform:?} {name:?}");
                }
                assert!(
                    !base.join("uname-called").exists(),
                    "{platform:?} {name:?}: uname ran"
                );
            }
        }
    }

    /// The buildctl argv the last run of [`build_script_harness`]'s runner
    /// recorded, one argument per entry; `None` when buildctl did not run.
    #[cfg(unix)]
    fn argv_of(base: &std::path::Path) -> Option<Vec<String>> {
        std::fs::read_to_string(base.join("called"))
            .ok()
            .map(|a| a.lines().map(str::to_string).collect())
    }

    /// SCARAB_BUILD_PLATFORM names the platform an instance builds: one
    /// this library builds is passed to BuildKit as `--opt platform=`,
    /// right after the Dockerfile and before the build arguments, on a
    /// node of its architecture. Any other spelling exits 2 before buildctl
    /// runs.
    #[cfg(unix)]
    #[test]
    fn platform_values() {
        let (tmp, run) = build_script_harness(false);
        let base = tmp.path().canonicalize().unwrap();
        for (platform, node) in [
            ("linux/amd64/v3", "x86_64"),
            ("linux/arm/v7", "armv7l"),
            ("linux/riscv64", "riscv64"),
        ] {
            let (out, reached) = run(&[
                ("SCARAB_BUILD_PLATFORM", platform),
                ("STUB_UNAME", node),
                ("SCARAB_BUILD_ARGS", "A=1"),
            ]);
            assert_eq!(
                (out.status.code(), reached),
                (Some(0), true),
                "{platform}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let argv = argv_of(&base).unwrap();
            let at = argv
                .iter()
                .position(|a| a == "filename=Dockerfile")
                .unwrap();
            assert_eq!(
                &argv[at + 1..at + 5],
                [
                    "--opt",
                    &format!("platform={platform}"),
                    "--opt",
                    "build-arg:A=1"
                ],
                "{platform}: {argv:?}"
            );
        }
        for platform in [
            "linux/amd64/v1",
            "linux/arm64/v8",
            "windows/amd64",
            "amd64",
            "linux/amd64 ",
            // `native` is one value of its own, never part of a list.
            "native ",
            "Native",
            "native,linux/amd64",
            // The node check cannot decide these: an x86_64 node never
            // passes 386, `uname -m` does not tell a mips byte order, and
            // BuildKit builds bare arm as arm/v7.
            "linux/386",
            "linux/arm",
            "linux/mips",
            "linux/mipsle",
            "linux/mips64",
            "linux/mips64le",
        ] {
            let (out, reached) = run(&[
                ("SCARAB_BUILD_PLATFORM", platform),
                ("STUB_UNAME", "x86_64"),
            ]);
            assert_eq!(
                (out.status.code(), reached),
                (Some(2), false),
                "{platform:?}"
            );
            assert!(
                !base.join("uname-called").exists(),
                "{platform:?}: refused before uname is read"
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stderr).trim_end(),
                format!(
                    "scarab: build refused: platform {platform} is not linux/<architecture>[/<variant>] of an architecture this library builds"
                ),
                "{platform:?}"
            );
        }
    }

    /// The node's architecture, read from `uname -m`, must be the
    /// platform's: an instance the placement map sent to the wrong nodes
    /// exits 2 before buildctl runs, naming both.
    #[cfg(unix)]
    #[test]
    fn node_arch_check() {
        let (_tmp, run) = build_script_harness(false);
        for (platform, node) in [
            ("linux/amd64", "x86_64"),
            ("linux/amd64", "amd64"),
            ("linux/arm64", "aarch64"),
            ("linux/arm64", "arm64"),
            ("linux/arm/v7", "armv7l"),
            ("linux/arm/v6", "armv6l"),
            ("linux/ppc64le", "ppc64le"),
            ("linux/s390x", "s390x"),
            ("linux/loong64", "loongarch64"),
        ] {
            let (out, reached) = run(&[("SCARAB_BUILD_PLATFORM", platform), ("STUB_UNAME", node)]);
            assert_eq!(
                (out.status.code(), reached),
                (Some(0), true),
                "{platform} on {node}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        for (platform, m, node) in [
            ("linux/arm64", "x86_64", "amd64"),
            ("linux/amd64", "armv7l", "arm"),
            ("linux/arm/v7", "aarch64", "arm64"),
            ("linux/amd64", "sparc64", "sparc64"),
        ] {
            let (out, reached) = run(&[("SCARAB_BUILD_PLATFORM", platform), ("STUB_UNAME", m)]);
            assert_eq!(
                (out.status.code(), reached),
                (Some(2), false),
                "{platform} on {m}"
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stderr).trim_end(),
                format!(
                    "scarab: build refused: this step builds {platform}, but its node's architecture is {node} (uname -m: {m}); the placement map routes this instance to the wrong nodes"
                )
            );
        }
    }

    /// A node whose architecture cannot be read (uname fails, or prints
    /// nothing) is refused, not guessed at.
    #[cfg(unix)]
    #[test]
    fn uname_failure_is_refused() {
        let (_tmp, run) = build_script_harness(false);
        for given in [
            &[("STUB_UNAME_EXIT", "1"), ("STUB_UNAME", "x86_64")][..],
            &[("STUB_UNAME", "")][..],
        ] {
            let mut given = given.to_vec();
            given.push(("SCARAB_BUILD_PLATFORM", "linux/amd64"));
            let (out, reached) = run(&given);
            assert_eq!((out.status.code(), reached), (Some(2), false), "{given:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stderr).trim_end(),
                "scarab: build refused: cannot read this node's architecture",
                "{given:?}"
            );
        }
    }

    /// `native`, the default `platforms` value, builds the node's own
    /// platform unchecked, and so does an empty or unset platform: no
    /// `--opt platform=`, and `uname` is not read, so a node of any
    /// architecture builds. A listed platform is checked against the node:
    /// on a node of another architecture it exits 2 before buildctl runs.
    #[cfg(unix)]
    #[test]
    fn a_native_build_does_no_arch_check() {
        let (tmp, run) = build_script_harness(false);
        let base = tmp.path().canonicalize().unwrap();
        for platform in ["native", "", UNSET] {
            let (out, reached) = run(&[
                ("SCARAB_BUILD_PLATFORM", platform),
                ("STUB_UNAME", "sparc64"),
            ]);
            assert_eq!(
                (out.status.code(), reached),
                (Some(0), true),
                "{platform:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let argv = argv_of(&base).unwrap();
            assert!(
                !argv.iter().any(|a| a.starts_with("platform=")),
                "{platform:?}: {argv:?}"
            );
            let at = argv
                .iter()
                .position(|a| a == "filename=Dockerfile")
                .unwrap();
            assert_eq!(argv[at + 1], "--output", "{platform:?}: {argv:?}");
            assert!(
                !base.join("uname-called").exists(),
                "{platform:?}: uname ran"
            );
        }
        let (out, reached) = run(&[
            ("SCARAB_BUILD_PLATFORM", "linux/amd64"),
            ("STUB_UNAME", "sparc64"),
        ]);
        assert_eq!((out.status.code(), reached), (Some(2), false));
        assert!(base.join("uname-called").exists(), "uname is read");
    }

    /// A listed platform keeps its own cache: `<cache_name>-<arch>`, or
    /// `buildkit-<arch>` with no name, after the platform the instance
    /// builds, its variant included, not the node's `uname -m`.
    #[cfg(unix)]
    #[test]
    fn per_arch_cache_suffix_from_platform() {
        let (tmp, run) = build_script_harness(false);
        let base = tmp.path().canonicalize().unwrap();
        for (platform, node, name, want) in [
            ("linux/amd64", "x86_64", "", "buildkit-amd64"),
            ("linux/arm/v7", "armv7l", "app", "app-arm-v7"),
            ("linux/amd64/v3", "x86_64", "c", "c-amd64-v3"),
            ("linux/arm64", "aarch64", "app", "app-arm64"),
        ] {
            let (out, reached) = run(&[
                ("SCARAB_BUILD_PLATFORM", platform),
                ("STUB_UNAME", node),
                ("SCARAB_BUILD_CACHE", "s3"),
                ("SCARAB_BUILD_CACHE_BUCKET", "acme-cache"),
                ("SCARAB_BUILD_CACHE_REGION", "ap-south-1"),
                ("SCARAB_BUILD_CACHE_NAME", name),
            ]);
            assert_eq!(
                (out.status.code(), reached),
                (Some(0), true),
                "{platform}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let argv = argv_of(&base).unwrap();
            let import = format!("type=s3,region=ap-south-1,bucket=acme-cache,name={want}");
            let export = format!("{import},mode=max");
            assert!(argv.contains(&import), "{platform}: {argv:?}");
            assert!(argv.contains(&export), "{platform}: {argv:?}");
            // The platform check reads uname once; the cache name does not.
            assert_eq!(
                std::fs::read_to_string(base.join("uname-called"))
                    .unwrap()
                    .lines()
                    .count(),
                1,
                "{platform}"
            );
        }
    }

    /// A fork's build still checks its platform against its node: the
    /// check comes before buildctl whether or not the image is pushed.
    #[cfg(unix)]
    #[test]
    fn fork_with_platform() {
        let (_tmp, run) = build_script_harness(false);
        let (out, reached) = run(&[
            ("SCARAB_FORK_PR", "true"),
            ("SCARAB_BUILD_PUSH", "true"),
            ("SCARAB_BUILD_PLATFORM", "linux/arm64"),
            ("STUB_UNAME", "x86_64"),
        ]);
        assert_eq!((out.status.code(), reached), (Some(2), false));
    }

    /// A layout needs the Step id for its path: a push with no SCARAB_STEP
    /// exits 2 before buildctl runs. An image kept in BuildKit needs no
    /// path, and builds.
    #[cfg(unix)]
    #[test]
    fn a_push_without_a_step_id_is_refused() {
        let (_tmp, run) = build_library_harness();
        assert_eq!(
            run(&[("SCARAB_BUILD_PUSH", "true"), ("SCARAB_STEP", "")]),
            (Some(2), false)
        );
        assert_eq!(
            run(&[("SCARAB_BUILD_PUSH", "false"), ("SCARAB_STEP", "")]),
            (Some(0), true)
        );
    }

    /// Metadata as buildctl writes it with `--metadata-file`: indented, with
    /// the descriptor's own nested `digest`, and the image digest `digest`.
    #[cfg(unix)]
    fn buildkit_metadata(digest: &str) -> String {
        format!(
            r#"{{
  "buildx.build.ref": "scarab/scarab0/abcdef",
  "containerimage.config.digest": "sha256:{config}",
  "containerimage.descriptor": {{
    "mediaType": "application/vnd.oci.image.manifest.v1+json",
    "digest": "{digest}",
    "size": 482
  }},
  "containerimage.digest": "{digest}"
}}
"#,
            config = "9".repeat(64)
        )
    }

    /// With results collected, the build Step's `image` result is BuildKit's
    /// metadata with `digest` (copied from `containerimage.digest`, a key a
    /// template can read with no `.` in it) and, when it wrote a layout,
    /// `layout` (the layout's path), added last. A fork's build writes no
    /// layout, so its result has `digest` and no `layout`.
    #[cfg(unix)]
    #[test]
    fn the_image_result_gains_digest_and_layout() {
        let (tmp, run) = build_script_harness(true);
        let base = tmp.path().canonicalize().unwrap();
        let ws = base.join("workspace");
        let digest = format!("sha256:{}", "b".repeat(64));
        let metadata = base.join("metadata.json");
        std::fs::write(&metadata, buildkit_metadata(&digest)).unwrap();
        let from_buildkit: serde_json::Value =
            serde_json::from_str(&buildkit_metadata(&digest)).unwrap();
        let meta = metadata.display().to_string();
        let result = base.join("results/image.json");
        for (fork, layout) in [
            (
                "false",
                Some(format!("{}/{}", ws.display(), layout_rel(BUILD_STEP))),
            ),
            ("true", None),
        ] {
            let _ = std::fs::remove_file(&result);
            let (out, reached) = run(&[
                ("SCARAB_BUILD_PUSH", "true"),
                ("SCARAB_FORK_PR", fork),
                ("STUB_METADATA", meta.as_str()),
            ]);
            assert_eq!(
                (out.status.code(), reached),
                (Some(0), true),
                "fork={fork}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = std::fs::read_to_string(&result).unwrap();
            let got: serde_json::Value = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("fork={fork}: not JSON ({e}): {text}"));
            for (key, value) in from_buildkit.as_object().unwrap() {
                assert_eq!(&got[key], value, "fork={fork}: {key} kept");
            }
            assert_eq!(got["digest"], digest.as_str(), "fork={fork}");
            assert_eq!(
                got.get("layout").and_then(|v| v.as_str()),
                layout.as_deref(),
                "fork={fork}"
            );
            assert!(
                !base.join("results/image.json.scarab").exists(),
                "fork={fork}"
            );
        }
    }

    /// Metadata the script cannot extend fails a build that wrote a layout
    /// (exit 2: the Step that pushes it needs `digest` and `layout`); a
    /// build that kept its image in BuildKit warns and keeps the result as
    /// BuildKit wrote it (exit 0).
    #[cfg(unix)]
    #[test]
    fn unreadable_metadata_fails_only_when_a_layout_was_written() {
        let (tmp, run) = build_script_harness(true);
        let base = tmp.path().canonicalize().unwrap();
        let result = base.join("results/image.json");
        let hex = "b".repeat(64);
        let one = format!(r#""containerimage.digest": "sha256:{hex}""#);
        let rows: [(&str, Option<String>, bool); 5] = [
            ("no metadata file", None, false),
            ("a symlink", Some(format!("{{{one}}}")), true),
            (
                "no containerimage.digest",
                Some(r#"{"containerimage.config.digest": "sha256:1"}"#.to_string()),
                false,
            ),
            ("two digests", Some(format!("{{{one},\n{one}}}")), false),
            ("not one object", Some(format!("[{{{one}}}]")), false),
        ];
        for (what, metadata, link) in &rows {
            let src = base.join("metadata.json");
            let _ = std::fs::remove_file(&src);
            let mut given = vec![];
            let meta = src.display().to_string();
            if let Some(m) = metadata {
                std::fs::write(&src, m).unwrap();
                given.push(("STUB_METADATA", meta.as_str()));
            }
            if *link {
                given.push(("STUB_META_LINK", "1"));
            }
            for push in ["true", "false"] {
                let _ = std::fs::remove_file(&result);
                let mut given = given.clone();
                given.push(("SCARAB_BUILD_PUSH", push));
                let (out, reached) = run(&given);
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(reached, "{what} push={push}");
                if push == "true" {
                    assert_eq!(out.status.code(), Some(2), "{what}: {stderr}");
                    continue;
                }
                assert_eq!(out.status.code(), Some(0), "{what}: {stderr}");
                assert!(
                    stderr.contains("scarab: warning: ")
                        && stderr.contains("the image result has no digest key"),
                    "{what}: {stderr}"
                );
                // Left as BuildKit wrote it: absent, or the same bytes.
                match metadata {
                    None => assert!(std::fs::symlink_metadata(&result).is_err(), "{what}"),
                    Some(m) => {
                        assert_eq!(&std::fs::read_to_string(&result).unwrap(), m, "{what}")
                    }
                }
            }
        }
    }

    /// buildctl runs as the script's child: its exit code is the Step's,
    /// and a failed build's result is not extended.
    #[cfg(unix)]
    #[test]
    fn the_build_exit_code_passes_through() {
        let (tmp, run) = build_script_harness(true);
        let base = tmp.path().canonicalize().unwrap();
        let metadata = base.join("metadata.json");
        let written = buildkit_metadata(&format!("sha256:{}", "b".repeat(64)));
        std::fs::write(&metadata, &written).unwrap();
        let meta = metadata.display().to_string();
        let (out, reached) = run(&[
            ("SCARAB_BUILD_PUSH", "true"),
            ("STUB_METADATA", meta.as_str()),
            ("STUB_EXIT", "7"),
        ]);
        assert_eq!((out.status.code(), reached), (Some(7), true));
        assert_eq!(
            std::fs::read_to_string(base.join("results/image.json")).unwrap(),
            written
        );
    }

    /// The config [`write_layout`] puts in a layout: one amd64 image, as the
    /// push Step reads its platform from it.
    #[cfg(unix)]
    const LAYOUT_CONFIG: &str =
        r#"{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#;

    /// The manifest [`write_layout`] puts in a layout: [`LAYOUT_CONFIG`] by
    /// digest and size, and no layers.
    #[cfg(unix)]
    fn layout_manifest() -> String {
        format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:{}","size":{}}},"layers":[]}}"#,
            scarab_storage::sha256_hex(LAYOUT_CONFIG.as_bytes()),
            LAYOUT_CONFIG.len()
        )
    }

    /// The digest of [`layout_manifest`]: the image the build Step built.
    #[cfg(unix)]
    fn layout_digest() -> String {
        format!(
            "sha256:{}",
            scarab_storage::sha256_hex(layout_manifest().as_bytes())
        )
    }

    /// The push Step's script from `libs/build.yaml`, pointed at a temp
    /// workspace holding the layout the build Step writes, a temp results
    /// directory, and a stub `crane` on `PATH` that appends each call's
    /// arguments, one call per line, to `called`. `crane push` prints the
    /// reference crane prints (with the digest it was asked to push, or
    /// `CRANE_DIGEST` when a case sets it). Returns the temp dir (workspace
    /// at `workspace/`, results at `results/`, a `registry/` beside them
    /// standing in for the credential mount) and a runner giving `(exit
    /// code, reached crane)` for the given values; the ones not given push
    /// `registry.example/app:1` from a non-fork Run with one build Step,
    /// [`BUILD_STEP`], whose result named the layout and its digest.
    #[cfg(unix)]
    fn push_library_harness() -> (
        tempfile::TempDir,
        impl Fn(&[(&str, &str)]) -> (Option<i32>, bool),
    ) {
        use std::os::unix::fs::PermissionsExt;

        let script = build_library_script("push");
        let env = build_library_env("push");
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let ws = base.join("workspace");
        let results = base.join("results");
        let outside = base.join("registry");
        let bin = base.join("bin");
        for d in [&ws, &results, &outside, &bin] {
            std::fs::create_dir(d).unwrap();
        }
        std::fs::write(outside.join("config.json"), "{}").unwrap();
        let record = base.join("called");
        let stub = bin.join("crane");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n[ \"$1\" != push ] || echo \"${{3%%@*}}@${{CRANE_DIGEST:-${{3##*@}}}}\"\n",
                record.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let pinned = format!("root={WORKSPACE_MOUNT_PATH}\n");
        assert!(script.contains(&pinned) && script.contains("crane push "));
        assert!(script.contains("/scarab/results"));
        let script = script
            .replace(&pinned, &format!("root='{}'\n", ws.display()))
            .replace("/scarab/results", &results.display().to_string());
        let layouts = format!(
            "{} {}",
            ws.join(layout_rel(BUILD_STEP)).display(),
            layout_digest()
        );
        let run = move |given: &[(&str, &str)]| {
            let _ = std::fs::remove_file(&record);
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args(["-c", &script, "scarab-push"])
                .current_dir(&base)
                .env("PATH", &path);
            // No registry login unless a case gives one.
            for name in [
                "DOCKER_CONFIG",
                "CRANE_DIGEST",
                "SCARAB_PUSH_EXTRA_TAGS",
                "SCARAB_PUSH_ARCH_TAGS",
            ] {
                cmd.env_remove(name);
            }
            for (name, value) in [
                ("SCARAB_PUSH", "true"),
                ("SCARAB_PUSH_IMAGE", "registry.example/app:1"),
                ("SCARAB_PUSH_INSECURE", "false"),
                ("SCARAB_PUSH_LAYOUTS", layouts.as_str()),
                ("SCARAB_PUSH_LAYOUT_COUNT", "1"),
                ("SCARAB_FORK_PR", "false"),
            ]
            .into_iter()
            .chain(given.iter().copied())
            {
                assert!(
                    !name.starts_with("SCARAB_PUSH") || env.iter().any(|e| e == name),
                    "the push Step sets no {name}: {env:?}"
                );
                cmd.env(name, value);
            }
            let out = cmd.output().unwrap();
            (out.status.code(), record.exists())
        };
        (tmp, run)
    }

    /// The `index.json` of a layout whose manifests are `digests`, written
    /// the way BuildKit writes it.
    #[cfg(unix)]
    fn layout_index(digests: &[&str]) -> String {
        let manifests: Vec<String> = digests
            .iter()
            .map(|d| {
                format!(
                    r#"{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{d}","size":2,"annotations":{{"org.opencontainers.image.ref.name":"1"}}}}"#
                )
            })
            .collect();
        format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[{}]}}"#,
            manifests.join(",")
        )
    }

    /// Writes the layout the build Step leaves in `ws`: plain directories
    /// and regular files, with an index.json naming one manifest,
    /// [`layout_manifest`], stored under its digest [`layout_digest`],
    /// beside its config [`LAYOUT_CONFIG`]. It is at
    /// `.scarab-build/<key>/oci`, the key that of the build Step
    /// [`BUILD_STEP`].
    #[cfg(unix)]
    fn write_layout(ws: &std::path::Path) {
        write_layout_at(&ws.join(layout_rel(BUILD_STEP)));
    }

    /// [`write_layout`] at the layout directory `oci`.
    #[cfg(unix)]
    fn write_layout_at(oci: &std::path::Path) {
        let blobs = oci.join("blobs/sha256");
        std::fs::create_dir_all(&blobs).unwrap();
        std::fs::create_dir_all(oci.join("ingest")).unwrap();
        std::fs::write(oci.join("oci-layout"), "{}").unwrap();
        std::fs::write(oci.join("index.json"), layout_index(&[&layout_digest()])).unwrap();
        std::fs::write(
            blobs.join(scarab_storage::sha256_hex(LAYOUT_CONFIG.as_bytes())),
            LAYOUT_CONFIG,
        )
        .unwrap();
        std::fs::write(
            blobs.join(layout_digest().trim_start_matches("sha256:")),
            layout_manifest(),
        )
        .unwrap();
    }

    /// With one build Step the push Step pushes its layout by digest with
    /// crane, tags it with `image`'s tag, writes the pushed reference as its
    /// `push` result, and removes the layout so later Steps do not receive
    /// it. `insecure_push` adds `--insecure` to each crane call when the
    /// Step holds no registry login, is refused (exit 2) when it holds one,
    /// since `--insecure` also skips TLS verification, and anything but
    /// `true` or `false` is refused.
    #[cfg(unix)]
    #[test]
    fn the_push_step_pushes_the_layout_and_reports_the_digest() {
        let (tmp, run) = push_library_harness();
        let base = tmp.path().canonicalize().unwrap();
        let ws = base.join("workspace");
        let called = || std::fs::read_to_string(base.join("called")).unwrap();
        let digest = layout_digest();

        write_layout(&ws);
        assert_eq!(run(&[]), (Some(0), true));
        let layout = ws.join(layout_rel(BUILD_STEP)).display().to_string();
        assert_eq!(
            called().lines().collect::<Vec<_>>(),
            [
                format!("push {layout} registry.example/app@{digest}"),
                format!("tag registry.example/app@{digest} 1"),
            ]
        );
        let result: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(base.join("results/push.json")).unwrap())
                .unwrap();
        assert_eq!(result["digest"], digest.as_str());
        assert_eq!(
            result["ref"],
            format!("registry.example/app@{digest}").as_str()
        );
        assert!(!ws.join(".scarab-build").exists(), "the layout is removed");

        write_layout(&ws);
        assert_eq!(run(&[("SCARAB_PUSH_INSECURE", "true")]), (Some(0), true));
        let calls = called();
        assert_eq!(calls.lines().count(), 2, "{calls}");
        assert!(calls.lines().all(|c| c.ends_with(" --insecure")), "{calls}");
        // A registry login at $DOCKER_CONFIG/config.json (the credential
        // mount, or a profile's /ecr-login): refused before crane runs.
        write_layout(&ws);
        let login = base.join("registry").display().to_string();
        assert_eq!(
            run(&[
                ("SCARAB_PUSH_INSECURE", "true"),
                ("DOCKER_CONFIG", login.as_str()),
            ]),
            (Some(2), false)
        );
        // The same login without insecure_push pushes.
        assert_eq!(run(&[("DOCKER_CONFIG", login.as_str())]), (Some(0), true));
        assert!(!called().contains("--insecure"));
        write_layout(&ws);
        assert_eq!(run(&[("SCARAB_PUSH_INSECURE", "yes")]), (Some(2), false));
        // No layout to push is a failure, not a silent success.
        std::fs::remove_dir_all(ws.join(".scarab-build")).unwrap();
        assert_eq!(run(&[]), (Some(2), false));
    }

    /// With `push: false`, or for a fork pull request (SCARAB_FORK_PR is
    /// `true`, or any value but `false`), the push Step exits 0 without
    /// running crane, writes no `push` result, and leaves the workspace as
    /// it is: the builds of such a Run wrote no layout, so there is none to
    /// remove.
    #[cfg(unix)]
    #[test]
    fn the_push_step_does_not_push_when_not_asked_or_for_a_fork() {
        let (tmp, run) = push_library_harness();
        let base = tmp.path().canonicalize().unwrap();
        let ws = base.join("workspace");
        for given in [
            &[("SCARAB_PUSH", "false")][..],
            &[("SCARAB_FORK_PR", "true")][..],
            &[("SCARAB_FORK_PR", "")][..],
        ] {
            write_layout(&ws);
            assert_eq!(run(given), (Some(0), false), "{given:?}");
            assert!(
                ws.join(layout_rel(BUILD_STEP)).join("index.json").is_file(),
                "{given:?}"
            );
            assert!(!base.join("results/push.json").exists(), "{given:?}");
        }
    }

    // Attack: a Step before the push Step (or a Dockerfile RUN, which shares the build Pod) plants a symlink in the layout, or replaces the layout or its directory with a symlink, pointing at the credential mount, so crane uploads /scarab/registry/config.json as a blob; or plants a FIFO that hangs crane. Safe outcome: exit 2 before crane runs, and the credential file is untouched.
    #[cfg(unix)]
    #[test]
    fn the_push_step_refuses_a_layout_with_a_symlink_or_outside_the_workspace() {
        use std::os::unix::fs::symlink;

        use std::os::unix::fs::PermissionsExt;

        let (tmp, run) = push_library_harness();
        let base = tmp.path().canonicalize().unwrap();
        let ws = base.join("workspace");
        let secret = base.join("registry/config.json");
        let key = layout_key(BUILD_STEP);
        let keyed = ws.join(".scarab-build").join(&key);
        let oci = ws.join(layout_rel(BUILD_STEP));
        let blobs = oci.join("blobs/sha256");
        let reset = || {
            // The unreadable-directory row leaves `ingest` mode 000.
            let _ = std::fs::set_permissions(
                oci.join("ingest"),
                std::fs::Permissions::from_mode(0o755),
            );
            let _ = std::fs::remove_file(ws.join(".scarab-build"));
            let _ = std::fs::remove_dir_all(ws.join(".scarab-build"));
            let _ = std::fs::remove_dir_all(ws.join("sibling"));
            write_layout(&ws);
        };
        let plants: [(&str, Box<dyn Fn()>); 9] = [
            (
                "a blob that links to the credential",
                Box::new(|| symlink(&secret, blobs.join("cd".repeat(32))).unwrap()),
            ),
            (
                "index.json that links to the credential",
                Box::new(|| {
                    std::fs::remove_file(oci.join("index.json")).unwrap();
                    symlink("../../../../registry/config.json", oci.join("index.json")).unwrap();
                }),
            ),
            (
                "a blobs directory that links out",
                Box::new(|| {
                    std::fs::remove_dir_all(oci.join("blobs")).unwrap();
                    symlink(base.join("registry"), oci.join("blobs")).unwrap();
                }),
            ),
            (
                "an oci directory that links out",
                Box::new(|| {
                    std::fs::remove_dir_all(&oci).unwrap();
                    symlink(base.join("registry"), &oci).unwrap();
                }),
            ),
            (
                "a .scarab-build/<key> that links out to a layout",
                Box::new(|| {
                    std::fs::remove_dir_all(&keyed).unwrap();
                    let out = base.join("elsewhere");
                    let _ = std::fs::remove_dir_all(&out);
                    write_layout(&out);
                    symlink(out.join(".scarab-build").join(&key), &keyed).unwrap();
                }),
            ),
            (
                "a .scarab-build/<key> that links to a layout elsewhere in the workspace",
                Box::new(|| {
                    std::fs::remove_dir_all(&keyed).unwrap();
                    write_layout(&ws.join("sibling"));
                    symlink(ws.join("sibling/.scarab-build").join(&key), &keyed).unwrap();
                }),
            ),
            (
                ".scarab-build linking outside the workspace",
                Box::new(|| {
                    std::fs::remove_dir_all(ws.join(".scarab-build")).unwrap();
                    let out = base.join("elsewhere");
                    let _ = std::fs::remove_dir_all(&out);
                    write_layout(&out);
                    symlink(out.join(".scarab-build"), ws.join(".scarab-build")).unwrap();
                }),
            ),
            (
                "a FIFO in the layout",
                Box::new(|| {
                    let fifo = blobs.join("ef".repeat(32));
                    let ok = std::process::Command::new("mkfifo")
                        .arg(&fifo)
                        .status()
                        .unwrap()
                        .success();
                    assert!(ok, "mkfifo");
                }),
            ),
            // find cannot list a directory it cannot read, and would not
            // report the symlink inside it. As root this row passes through
            // the odd-file branch (find reads the directory and reports the
            // symlink), so it is evidence for the failed-find refusal only
            // on a non-root runner.
            (
                "a directory find cannot read, hiding a symlink",
                Box::new(|| {
                    symlink(&secret, oci.join("ingest/x")).unwrap();
                    std::fs::set_permissions(
                        oci.join("ingest"),
                        std::fs::Permissions::from_mode(0o000),
                    )
                    .unwrap();
                }),
            ),
        ];
        for (what, plant) in &plants {
            reset();
            plant();
            assert_eq!(run(&[]), (Some(2), false), "{what}");
            assert_eq!(std::fs::read_to_string(&secret).unwrap(), "{}", "{what}");
        }
        reset();
        assert_eq!(run(&[]), (Some(0), true), "the clean layout pushes");
    }

    // Attack: a process a Dockerfile RUN left behind rewrites the layout after BuildKit wrote it, before the push Step reads it: index.json names another image (whose blob hashes right), the manifest blob is changed under its name, index.json names two images, or names none; or the build Step's result names another digest, no digest, or no layout. Safe outcome: exit 2 before crane runs, and no `push` result. If crane then reports a digest other than the layout's, the Step fails (exit 1) and writes no `push` result.
    #[cfg(unix)]
    #[test]
    fn the_push_step_pushes_only_the_image_the_build_step_built() {
        let (tmp, run) = push_library_harness();
        let base = tmp.path().canonicalize().unwrap();
        let ws = base.join("workspace");
        let oci = ws.join(layout_rel(BUILD_STEP));
        let result = base.join("results/push.json");
        // Another manifest, stored under its own digest: sha256("[]").
        let other = "sha256:4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945";
        let other_blob = oci
            .join("blobs/sha256")
            .join(other.trim_start_matches("sha256:"));
        let reset = || {
            let _ = std::fs::remove_dir_all(ws.join(".scarab-build"));
            let _ = std::fs::remove_file(&result);
            write_layout(&ws);
        };
        let index = |digests: &[&str]| {
            std::fs::write(oci.join("index.json"), layout_index(digests)).unwrap()
        };
        let plants: [(&str, Box<dyn Fn()>); 5] = [
            (
                "index.json names another image",
                Box::new(|| {
                    std::fs::write(&other_blob, "[]").unwrap();
                    index(&[other]);
                }),
            ),
            (
                "the manifest is changed under its name",
                Box::new(|| {
                    std::fs::write(
                        oci.join("blobs/sha256")
                            .join(layout_digest().trim_start_matches("sha256:")),
                        "[]",
                    )
                    .unwrap()
                }),
            ),
            (
                "index.json names two images",
                Box::new(|| {
                    std::fs::write(&other_blob, "[]").unwrap();
                    index(&[&layout_digest(), other]);
                }),
            ),
            ("index.json names no image", Box::new(|| index(&[]))),
            (
                "index.json is gone",
                Box::new(|| std::fs::remove_file(oci.join("index.json")).unwrap()),
            ),
        ];
        for (what, plant) in &plants {
            reset();
            plant();
            assert_eq!(run(&[]), (Some(2), false), "{what}");
            assert!(!result.exists(), "{what}");
        }
        // The build Step's result named another digest, no digest, or no
        // layout (the library renders a placeholder line for that build).
        let path = oci.display().to_string();
        for layouts in [
            format!("{path} {other}"),
            format!("{path} "),
            path.clone(),
            "(native wrote no layout)".to_string(),
            String::new(),
        ] {
            reset();
            assert_eq!(
                run(&[("SCARAB_PUSH_LAYOUTS", layouts.as_str())]),
                (Some(2), false),
                "{layouts:?}"
            );
            assert!(!result.exists(), "{layouts:?}");
        }
        // crane reports a digest other than the layout's.
        reset();
        assert_eq!(run(&[("CRANE_DIGEST", other)]), (Some(1), true));
        assert!(!result.exists(), "no push result for a digest that differs");
        // The image the build Step built pushes.
        reset();
        assert_eq!(run(&[]), (Some(0), true));
        assert!(result.exists());
    }

    #[test]
    fn oidc_token_is_tmpfs_mounted_never_env() {
        let step = step_with_attempt("run-1", "deploy", "a1");
        let mut spec = busybox();
        spec.oidc_token = Some("eyJhbGciOi.sekret-oidc-jwt.sig".into());
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let c = &pod.spec.as_ref().unwrap().containers[0];
        let env = c.env.as_ref().unwrap();
        assert_eq!(
            env.iter()
                .find(|e| e.name == "SCARAB_OIDC_TOKEN_FILE")
                .and_then(|e| e.value.clone()),
            Some("/scarab/oidc/token".to_string())
        );
        // THE INVARIANT (ADR-0015): the token itself never rides in env.
        assert!(env
            .iter()
            .all(|e| e.value.as_deref() != spec.oidc_token.as_deref()));
        let m = c
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == "scarab-oidc-token")
            .unwrap();
        assert_eq!(m.mount_path, "/scarab/oidc");
        assert_eq!(m.read_only, Some(true));
        let vols = pod.spec.as_ref().unwrap().volumes.as_ref().unwrap();
        let v = vols.iter().find(|v| v.name == "scarab-oidc-token").unwrap();
        assert_eq!(
            v.secret.as_ref().unwrap().secret_name.as_deref(),
            Some("scarab-x-v-oidc")
        );

        // OIDC disabled (no token) => none of the machinery appears.
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let c = &pod.spec.as_ref().unwrap().containers[0];
        assert!(c
            .env
            .as_ref()
            .unwrap()
            .iter()
            .all(|e| e.name != "SCARAB_OIDC_TOKEN_FILE"));
        assert!(pod.spec.as_ref().unwrap().volumes.is_none());
    }

    #[test]
    fn artifact_globs_match_segments_and_extensions() {
        assert!(glob_match("dist/*", "dist/app.tar.gz"));
        assert!(glob_match("*.tar.gz", "release.tar.gz"));
        assert!(glob_match("coverage/*.html", "coverage/index.html"));
        assert!(!glob_match("*.html", "coverage.txt"));
        assert!(glob_match("exact.txt", "exact.txt"));
        assert!(!glob_match("exact.txt", "other.txt"));
    }

    #[test]
    fn workspace_pods_get_the_artifacts_volume_and_globs_annotation() {
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let mut spec = busybox();
        spec.artifacts = vec!["dist/*".into()];
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let c = &pod.spec.as_ref().unwrap().containers[0];
        let m = c
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == "scarab-artifacts")
            .expect("artifacts mount");
        assert_eq!(m.mount_path, "/scarab/artifacts");
        assert!(c.env.as_ref().unwrap().iter().any(
            |e| e.name == "SCARAB_ARTIFACTS" && e.value.as_deref() == Some("/scarab/artifacts")
        ));
        assert_eq!(
            pod.metadata
                .annotations
                .as_ref()
                .unwrap()
                .get("scarab.io/artifact-globs")
                .map(String::as_str),
            Some(r#"["dist/*"]"#)
        );
        // The egress container (the harvest surface) also mounts it.
        let inits = pod.spec.as_ref().unwrap().init_containers.as_ref().unwrap();
        let egress = inits
            .iter()
            .find(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
            .unwrap();
        assert!(egress
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .any(|m| m.name == "scarab-artifacts"));

        // No workspace flow => no artifacts machinery.
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        assert!(pod.spec.as_ref().unwrap().volumes.is_none());
    }

    #[test]
    fn declared_outputs_ride_the_pod_annotation() {
        // ADR-0007 per-path publishing: the authored `outputs:` must live ON THE
        // POD, because the egress prune runs in `drive_workspace` — which may be
        // a *different* control plane after a restart and has no in-memory spec.
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let mut spec = busybox();
        spec.workspace_outputs = vec!["dist".into(), "reports/junit".into()];
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        assert_eq!(
            pod.metadata
                .annotations
                .as_ref()
                .unwrap()
                .get(ANNOTATION_WS_OUTPUTS)
                .map(String::as_str),
            Some("dist,reports/junit"),
            "the declared paths must be recoverable from the Pod alone"
        );

        // No `outputs:` => no annotation at all, which is what the egress leg
        // reads as "publish the whole workspace" (the implicit default).
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        assert!(
            !pod.metadata
                .annotations
                .as_ref()
                .is_some_and(|a| a.contains_key(ANNOTATION_WS_OUTPUTS)),
            "absent, not empty — an empty annotation would be an ambiguous encoding"
        );
    }

    /// git-bug 7f05f39: `ANNOTATION_WS_INPUTS` used to be inserted **even when
    /// empty**, which made one key carry two different questions — "is this a
    /// workspace Pod" (present) and "does it need a feed" (non-empty). It is now
    /// written only when there ARE inputs, and it is evidence rather than control
    /// flow: `drive_workspace` no longer reads it, and the fetcher gets its roots
    /// from its own container env.
    #[test]
    fn the_inputs_annotation_is_absent_when_there_are_no_inputs() {
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        // A workspace Pod with no `needs:` — the shape of every `clone` step and
        // every first step in a pipeline.
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        assert!(
            !pod.metadata
                .annotations
                .as_ref()
                .is_some_and(|a| a.contains_key(ANNOTATION_WS_INPUTS)),
            "absent, not empty: an always-present key cannot answer two questions"
        );
        // …and it IS a workspace Pod all the same — proven by the machinery, not
        // by an annotation.
        let ps = pod.spec.as_ref().unwrap();
        assert!(ps
            .init_containers
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| c.name == WORKSPACE_EGRESS_CONTAINER));
        assert_eq!(ps.security_context.as_ref().unwrap().fs_group, Some(65532));

        let mut with_inputs = busybox();
        with_inputs.workspace_inputs = vec!["tree-a".into()];
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &with_inputs,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        assert_eq!(
            pod.metadata.annotations.as_ref().unwrap()[ANNOTATION_WS_INPUTS],
            "tree-a"
        );
    }

    #[test]
    fn workspace_pods_trust_the_provisioned_workspace_for_git() {
        // The clone step provisions /workspace as a different uid than most
        // consuming steps; git would refuse it ("dubious ownership"). The
        // executor marks it trusted via env-based git config so no pipeline
        // author has to — present iff the workspace flow is on.
        let step = step_with_attempt("run-1", "version", "a1");
        let fetch = sample_fetch();
        let env_of = |workspace: bool| {
            build_pod(
                "scarab-x",
                "ns",
                &step,
                &busybox(),
                None,
                DEFAULT_STEP_TIMEOUT_SECS,
                workspace,
                workspace.then_some(&fetch),
            )
            .spec
            .unwrap()
            .containers[0]
                .env
                .clone()
                .unwrap_or_default()
        };
        let val = |env: &[EnvVar], k: &str| {
            env.iter()
                .find(|e| e.name == k)
                .and_then(|e| e.value.clone())
        };

        let on = env_of(true);
        assert_eq!(val(&on, "GIT_CONFIG_COUNT").as_deref(), Some("1"));
        assert_eq!(
            val(&on, "GIT_CONFIG_KEY_0").as_deref(),
            Some("safe.directory")
        );
        assert_eq!(val(&on, "GIT_CONFIG_VALUE_0").as_deref(), Some("*"));

        // No workspace flow => don't inject it.
        let off = env_of(false);
        assert!(val(&off, "GIT_CONFIG_COUNT").is_none());
    }

    #[test]
    fn pod_state_maps_phases_and_exit_code() {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateTerminated, ContainerStatus, PodStatus,
        };

        let with_phase = |phase: &str, exit: Option<i32>| {
            let container_statuses = exit.map(|code| {
                vec![ContainerStatus {
                    name: "step".into(),
                    state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            exit_code: code,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]
            });
            Pod {
                status: Some(PodStatus {
                    phase: Some(phase.into()),
                    container_statuses,
                    ..Default::default()
                }),
                ..Default::default()
            }
        };

        assert_eq!(pod_state(&with_phase("Pending", None)), ExecState::Pending);
        assert_eq!(pod_state(&with_phase("Running", None)), ExecState::Running);
        assert_eq!(
            pod_state(&with_phase("Succeeded", Some(0))),
            ExecState::Succeeded
        );
        // A container exit code is the step's own verdict (ADR-0047).
        assert_eq!(
            pod_state(&with_phase("Failed", Some(1))),
            ExecState::Failed {
                exit_code: Some(1),
                class: FailureClass::Step,
                cause: None,
            }
        );
        assert_eq!(pod_state(&with_phase("Unknown", None)), ExecState::Lost);
        // No status yet -> not scheduled -> Pending.
        assert_eq!(pod_state(&Pod::default()), ExecState::Pending);
    }

    /// A workspace Pod, with the step container terminated at `exit`, the egress
    /// sidecar either still running or terminated, and the harvested-artifact
    /// annotation optionally recorded.
    fn settling_pod(phase: &str, exit: i32, egress_running: bool, harvested: bool) -> Pod {
        // `snapshotted: true` is the normal case for the artifact-barrier tests:
        // they are about the artifact index, and a green settle records the
        // workspace root first. The ADR-0061 part 4 tests use the raw builder to
        // say otherwise.
        settling_pod_with(phase, exit, egress_running, harvested, true)
    }

    fn settling_pod_with(
        phase: &str,
        exit: i32,
        egress_running: bool,
        harvested: bool,
        snapshotted: bool,
    ) -> Pod {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateRunning, ContainerStateTerminated, ContainerStatus,
            PodStatus,
        };
        let terminated = |name: &str, code: i32| ContainerStatus {
            name: name.into(),
            state: Some(ContainerState {
                terminated: Some(ContainerStateTerminated {
                    exit_code: code,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let egress = if egress_running {
            ContainerStatus {
                name: WORKSPACE_EGRESS_CONTAINER.into(),
                state: Some(ContainerState {
                    running: Some(ContainerStateRunning::default()),
                    ..Default::default()
                }),
                ..Default::default()
            }
        } else {
            terminated(WORKSPACE_EGRESS_CONTAINER, 0)
        };
        let mut annotations = std::collections::BTreeMap::new();
        if harvested {
            annotations.insert(
                ANNOTATION_ARTIFACTS.to_string(),
                "[{\"name\":\"dist/report.html\",\"size\":11,\
                 \"content_type\":\"text/html\",\"object_key\":\"artifacts/r/dist/report.html\"}]"
                    .to_string(),
            );
        }
        if snapshotted {
            annotations.insert(ANNOTATION_WS_ROOT.to_string(), "a".repeat(64));
        }
        Pod {
            metadata: ObjectMeta {
                name: Some("scarab-x".into()),
                annotations: (!annotations.is_empty()).then_some(annotations),
                ..Default::default()
            },
            // The SPEC matters now: `is_workspace_pod` derives "is this on the
            // workspace flow?" from the egress barrier container's presence here,
            // not from an annotation (git-bug 7f05f39).
            spec: Some(PodSpec {
                containers: vec![Container {
                    name: STEP_CONTAINER.to_string(),
                    ..Default::default()
                }],
                init_containers: Some(vec![Container {
                    name: WORKSPACE_EGRESS_CONTAINER.to_string(),
                    restart_policy: Some("Always".to_string()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            status: Some(PodStatus {
                phase: Some(phase.into()),
                container_statuses: Some(vec![terminated(STEP_CONTAINER, exit)]),
                init_container_statuses: Some(vec![egress]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// 98ea804: the settle barrier. The artifact index is patched onto the Pod by
    /// the egress sidecar AFTER the step container exits, but the orchestrator
    /// indexes artifacts off the terminal verdict exactly once — so Succeeded must
    /// be withheld until that sidecar has terminated (the settle-complete signal),
    /// while every failure verdict the settle cannot inform passes through so
    /// infra faults are never masked.
    #[test]
    fn succeeded_is_withheld_until_the_settle_sidecar_has_finished() {
        // Step exited 0, settle still in flight -> NOT terminal yet.
        assert_eq!(
            settled_state(&settling_pod("Succeeded", 0, true, false), true, NOW),
            ExecState::Running,
            "reporting Succeeded here loses the artifact index permanently"
        );
        // Sidecar gone = settle recorded -> the real verdict.
        assert_eq!(
            settled_state(&settling_pod("Succeeded", 0, false, true), true, NOW),
            ExecState::Succeeded
        );
    }

    // ------------------------------------------------------------------
    // ADR-0042 / judge-b23 J1: `Succeeded` is withheld while the
    // results-egress sidecar's drain is in flight, on workspace and
    // non-workspace Pods alike — the engine completes DeploymentRequests from
    // the STORED results at `Succeeded`, and the sidecar's POST commits them.
    // ------------------------------------------------------------------

    /// A fixed wall clock for the pure verdict functions. The fixture Pods
    /// carry no `finishedAt` unless a test sets one (`step_finished_at`), so
    /// at `NOW` no results-drain bound applies to them.
    const NOW: i64 = 1_800_000_000;

    /// `pod` with its step container's terminated state stamped
    /// `finishedAt = at` (unix seconds).
    fn step_finished_at(mut pod: Pod, at: i64) -> Pod {
        let terminated = pod
            .status
            .as_mut()
            .and_then(|s| s.container_statuses.as_mut())
            .and_then(|cs| cs.iter_mut().find(|c| c.name == STEP_CONTAINER))
            .and_then(|c| c.state.as_mut())
            .and_then(|st| st.terminated.as_mut())
            .expect("fixture has a terminated step container");
        terminated.finished_at = Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
            k8s_openapi::jiff::Timestamp::from_second(at).expect("valid timestamp"),
        ));
        pod
    }

    /// A results-egress sidecar status in `state` (with an optional previous
    /// termination).
    fn results_status(
        state: k8s_openapi::api::core::v1::ContainerState,
        last_terminated: bool,
    ) -> k8s_openapi::api::core::v1::ContainerStatus {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateTerminated, ContainerStatus,
        };
        ContainerStatus {
            name: RESULTS_EGRESS_CONTAINER.into(),
            state: Some(state),
            last_state: last_terminated.then(|| ContainerState {
                terminated: Some(ContainerStateTerminated {
                    exit_code: 1,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn results_running() -> k8s_openapi::api::core::v1::ContainerState {
        k8s_openapi::api::core::v1::ContainerState {
            running: Some(Default::default()),
            ..Default::default()
        }
    }

    fn results_terminated(code: i32) -> k8s_openapi::api::core::v1::ContainerState {
        k8s_openapi::api::core::v1::ContainerState {
            terminated: Some(k8s_openapi::api::core::v1::ContainerStateTerminated {
                exit_code: code,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// `pod` with the results-egress native sidecar declared in its spec and,
    /// when `status` is `Some`, that sidecar's status appended.
    fn with_results_sidecar(
        mut pod: Pod,
        status: Option<k8s_openapi::api::core::v1::ContainerStatus>,
    ) -> Pod {
        let spec = pod.spec.get_or_insert_with(Default::default);
        spec.init_containers
            .get_or_insert_with(Vec::new)
            .push(Container {
                name: RESULTS_EGRESS_CONTAINER.to_string(),
                restart_policy: Some("Always".to_string()),
                ..Default::default()
            });
        if let Some(status) = status {
            pod.status
                .get_or_insert_with(Default::default)
                .init_container_statuses
                .get_or_insert_with(Vec::new)
                .push(status);
        }
        pod
    }

    /// A non-workspace step Pod in `phase`, its step container terminated at
    /// `exit` (no workspace egress barrier in its spec).
    fn plain_pod(phase: &str, exit: i32) -> Pod {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateTerminated, ContainerStatus, PodStatus,
        };
        Pod {
            spec: Some(PodSpec {
                containers: vec![Container {
                    name: STEP_CONTAINER.to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            status: Some(PodStatus {
                phase: Some(phase.into()),
                container_statuses: Some(vec![ContainerStatus {
                    name: STEP_CONTAINER.into(),
                    state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            exit_code: exit,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Non-workspace Pod (the `poll` branch that used to return `pod_state`
    /// verbatim): phase `Succeeded` while the results sidecar still runs —
    /// its POST may not have committed — is `Running`; once it terminated,
    /// exit 0 or not, the real verdict. A failed drain must not hang the
    /// step: it reads as results missing (D7), not as forever-Running.
    #[test]
    fn a_plain_pod_withholds_succeeded_until_the_results_drain_finished() {
        let draining = with_results_sidecar(
            plain_pod("Succeeded", 0),
            Some(results_status(results_running(), false)),
        );
        assert!(results_draining(&draining));
        assert_eq!(results_settled_state(&draining, NOW), ExecState::Running);

        for code in [0, 1, 137] {
            let done = with_results_sidecar(
                plain_pod("Succeeded", 0),
                Some(results_status(results_terminated(code), false)),
            );
            assert!(!results_draining(&done), "exit {code}");
            assert_eq!(
                results_settled_state(&done, NOW),
                ExecState::Succeeded,
                "exit {code}"
            );
        }

        // Declared but no status entry yet: nothing proves the drain is done.
        let unknown = with_results_sidecar(plain_pod("Succeeded", 0), None);
        assert_eq!(results_settled_state(&unknown, NOW), ExecState::Running);

        // A crash-looping sidecar the kubelet will not restart (waiting, with
        // a previous termination) has nothing in flight: no withholding.
        let waiting = with_results_sidecar(
            plain_pod("Succeeded", 0),
            Some(results_status(
                k8s_openapi::api::core::v1::ContainerState {
                    waiting: Some(Default::default()),
                    ..Default::default()
                },
                true,
            )),
        );
        assert_eq!(results_settled_state(&waiting, NOW), ExecState::Succeeded);
    }

    /// git-bug 0440e6a (red team R2-K1, K1): on a lost node `poll` reaches the
    /// ceiling verdict WITHOUT an exec into the frozen egress, and that verdict
    /// never reports green while the node took owed evidence with it.
    #[test]
    fn a_lost_node_past_the_ceiling_settles_without_an_exec_and_never_green_on_lost_evidence() {
        let finished = NOW - 10_000;
        let grace = 600;
        let bound = grace + RESULTS_DRAIN_SLACK_SECS;
        let past = finished + bound;
        let frozen = |exit: i32, harvested: bool, snapshotted: bool, declared: bool| {
            let mut pod = step_finished_at(
                settling_pod_with("Running", exit, true, harvested, snapshotted),
                finished,
            );
            pod.spec.as_mut().unwrap().termination_grace_period_seconds = Some(grace);
            if declared {
                pod.metadata
                    .annotations
                    .get_or_insert_with(Default::default)
                    .insert(
                        ANNOTATION_ARTIFACT_GLOBS.to_string(),
                        "[\"dist/**\"]".to_string(),
                    );
            }
            pod
        };
        let infra_lost = |state: ExecState| {
            matches!(
                state,
                ExecState::Failed {
                    exit_code: None,
                    class: FailureClass::Infra {
                        never_started: false
                    },
                    ..
                }
            )
        };

        // The leg: drive inside the ceiling and on a broken clock, skip past it.
        let pod = frozen(0, false, true, true);
        assert_eq!(workspace_leg(&pod, past - 1), WorkspaceLeg::Drive);
        assert_eq!(workspace_leg(&pod, i64::MIN), WorkspaceLeg::Drive);
        assert_eq!(workspace_leg(&pod, past), WorkspaceLeg::PastCeiling);
        let gone = step_finished_at(
            settling_pod_with("Running", 0, false, false, true),
            finished,
        );
        assert_eq!(
            workspace_leg(&gone, past),
            WorkspaceLeg::Drive,
            "an egress seen to terminate is driven (a no-op exec-wise), however late"
        );

        // A root and nothing owed: the step's exit 0 stands.
        assert_eq!(
            settled_state(&frozen(0, true, true, true), true, past),
            ExecState::Succeeded
        );
        // K1: a root, but DECLARED artifacts never harvested — the retried
        // infra failure, never a green step with its artifacts silently gone.
        assert!(infra_lost(settled_state(
            &frozen(0, false, true, true),
            true,
            past
        )));
        // Nothing declared: only the empty index was owed, which reads as [].
        assert_eq!(
            settled_state(&frozen(0, false, true, false), true, past),
            ExecState::Succeeded
        );
        // No artifact store wired: no harvest is ever owed.
        assert_eq!(
            settled_state(&frozen(0, false, true, true), false, past),
            ExecState::Succeeded
        );
        // No root: the snapshot is lost (ADR-0061 part 4).
        assert!(infra_lost(settled_state(
            &frozen(0, true, false, false),
            true,
            past
        )));

        // A non-zero exit held `Running` by the frozen egress: its own failure,
        // promptly — not a `Timeout` an hour later.
        assert!(matches!(
            settled_state(&frozen(3, false, false, true), true, past),
            ExecState::Failed {
                exit_code: Some(3),
                class: FailureClass::Step,
                ..
            }
        ));
        // Inside the ceiling it is still withheld while its harvest is owed.
        assert_eq!(
            settled_state(&frozen(3, false, false, true), true, past - 1),
            ExecState::Running
        );
    }

    /// git-bug 0440e6a, non-workspace half: a non-zero exit whose Pod phase is
    /// held `Running` by a results sidecar that never reports terminating is
    /// the step's own failure once the drain is overdue — not a `Timeout`.
    #[test]
    fn a_non_zero_exit_held_running_by_an_overdue_drain_fails_promptly() {
        let finished = NOW - 10_000;
        let held = |exit: i32| {
            step_finished_at(
                with_results_sidecar(
                    plain_pod("Running", exit),
                    Some(results_status(results_running(), false)),
                ),
                finished,
            )
        };
        assert!(matches!(
            results_settled_state(&held(2), NOW),
            ExecState::Failed {
                exit_code: Some(2),
                class: FailureClass::Step,
                ..
            }
        ));
        assert_eq!(results_settled_state(&held(0), NOW), ExecState::Succeeded);
        // Not yet overdue: withheld as before.
        assert_eq!(
            results_settled_state(&step_finished_at(held(2), NOW), NOW),
            ExecState::Running
        );
    }

    /// No results egress configured (no sidecar in the spec): the verdict is
    /// `pod_state`'s, unchanged — including a `Succeeded` with no init
    /// container statuses at all.
    #[test]
    fn a_pod_without_results_egress_is_unchanged() {
        let pod = plain_pod("Succeeded", 0);
        assert!(!results_draining(&pod));
        assert_eq!(results_settled_state(&pod, NOW), ExecState::Succeeded);
        assert_eq!(results_settled_state(&pod, NOW), pod_state(&pod));
    }

    /// git-bug 0cb5895: a results sidecar that terminated non-zero is a FAILED
    /// DELIVERY — named, with its exit code and the kubelet's reason — so the
    /// engine's DeploymentRequest-incomplete reason blames the delivery, not
    /// the author. Exit 0, no sidecar, a drain still in flight, and a sidecar
    /// never observed prove no failure: `None`, the author-facing reason
    /// stands. A crash-looping sidecar reports its previous termination.
    #[test]
    fn a_results_sidecar_that_exited_non_zero_is_a_failed_delivery() {
        let failed = with_results_sidecar(
            plain_pod("Succeeded", 0),
            Some(results_status(results_terminated(1), false)),
        );
        assert_eq!(
            pod_results_delivery_failure(&failed, NOW).as_deref(),
            Some("the results sidecar `scarab-results-egress` exited 1")
        );

        let mut killed = results_status(results_terminated(137), false);
        if let Some(t) = killed.state.as_mut().and_then(|s| s.terminated.as_mut()) {
            t.reason = Some("Error".into());
        }
        let killed = with_results_sidecar(plain_pod("Succeeded", 0), Some(killed));
        assert_eq!(
            pod_results_delivery_failure(&killed, NOW).as_deref(),
            Some("the results sidecar `scarab-results-egress` exited 137 (Error)")
        );

        // Waiting after a previous non-zero termination (results_status's
        // last_state exits 1): the failure is that previous termination.
        let crash_looped = with_results_sidecar(
            plain_pod("Succeeded", 0),
            Some(results_status(
                k8s_openapi::api::core::v1::ContainerState {
                    waiting: Some(Default::default()),
                    ..Default::default()
                },
                true,
            )),
        );
        assert_eq!(
            pod_results_delivery_failure(&crash_looped, NOW).as_deref(),
            Some("the results sidecar `scarab-results-egress` exited 1")
        );

        let delivered = with_results_sidecar(
            plain_pod("Succeeded", 0),
            Some(results_status(results_terminated(0), false)),
        );
        assert_eq!(
            pod_results_delivery_failure(&delivered, NOW),
            None,
            "exit 0"
        );
        assert_eq!(
            pod_results_delivery_failure(&plain_pod("Succeeded", 0), NOW),
            None,
            "no results sidecar declared"
        );
        let in_flight = with_results_sidecar(
            plain_pod("Succeeded", 0),
            Some(results_status(results_running(), false)),
        );
        assert_eq!(
            pod_results_delivery_failure(&in_flight, NOW),
            None,
            "still draining"
        );
        let unseen = with_results_sidecar(plain_pod("Succeeded", 0), None);
        assert_eq!(
            pod_results_delivery_failure(&unseen, NOW),
            None,
            "no status entry"
        );
    }

    /// git-bug f02588d: a node lost after the step exited 0 but before the
    /// kubelet reported the results sidecar terminating leaves the drain
    /// "in flight" forever. The withholding is bounded at the Pod's
    /// termination grace + slack after the step container's `finishedAt`;
    /// past it the step's exit 0 is released as `Succeeded` (not left to the
    /// engine's step timeout, which fails `Timeout` and is never retried),
    /// and the missing results' reason names the unconfirmed delivery.
    #[test]
    fn a_results_drain_never_seen_to_finish_stops_withholding_past_its_bound() {
        let finished = NOW - 1_000;
        let grace = 30;
        let bound = grace + RESULTS_DRAIN_SLACK_SECS;
        let with_grace = |mut pod: Pod| {
            pod.spec
                .get_or_insert_with(Default::default)
                .termination_grace_period_seconds = Some(grace);
            pod
        };
        // Both node-lost shapes: phase Succeeded (sidecar running / no
        // status), and phase Running held by the in-flight sidecar.
        for (phase, status) in [
            ("Succeeded", Some(results_status(results_running(), false))),
            ("Succeeded", None),
            ("Running", Some(results_status(results_running(), false))),
            ("Running", None),
        ] {
            let pod = with_grace(with_results_sidecar(
                step_finished_at(plain_pod(phase, 0), finished),
                status.clone(),
            ));
            let why = format!("{phase} / sidecar status {}", status.is_some());
            // Inside the bound: still withheld, and no failure is claimed.
            let inside = finished + bound - 1;
            assert_eq!(
                results_settled_state(&pod, inside),
                ExecState::Running,
                "{why}"
            );
            assert_eq!(pod_results_delivery_failure(&pod, inside), None, "{why}");
            // At / past the bound: released, the delivery named unconfirmed.
            for at in [finished + bound, NOW] {
                assert_eq!(
                    results_settled_state(&pod, at),
                    ExecState::Succeeded,
                    "{why} at +{}",
                    at - finished
                );
                assert_eq!(
                    pod_results_delivery_failure(&pod, at).as_deref(),
                    Some(
                        "the results sidecar `scarab-results-egress` never reported \
                         terminating within 330s of its drain beginning (its node may be \
                         lost), so the delivery is unconfirmed"
                    ),
                    "{why}"
                );
            }
        }

        // The Pod's own grace is honoured: a 600 s grace is not cut at 330 s.
        let long = with_results_sidecar(
            step_finished_at(plain_pod("Running", 0), finished),
            Some(results_status(results_running(), false)),
        );
        let mut long = long;
        long.spec.as_mut().unwrap().termination_grace_period_seconds = Some(600);
        assert_eq!(
            results_settled_state(&long, finished + 600 + RESULTS_DRAIN_SLACK_SECS - 1),
            ExecState::Running
        );
        assert_eq!(
            results_settled_state(&long, finished + 600 + RESULTS_DRAIN_SLACK_SECS),
            ExecState::Succeeded
        );

        // No `finishedAt` (the step's exit not reported): no bound, the
        // engine's step timeout stays the backstop.
        let unstamped = with_results_sidecar(
            plain_pod("Running", 0),
            Some(results_status(results_running(), false)),
        );
        assert_eq!(
            results_settled_state(&unstamped, i64::MAX),
            ExecState::Running
        );

        // Never promoted to `Succeeded`: a step that exited non-zero gets its
        // own failure (git-bug 0440e6a — not the step timeout), and a Pod
        // with no results sidecar declared stays `Running` (its `Running` is
        // not a drain's).
        let failed_step = with_grace(with_results_sidecar(
            step_finished_at(plain_pod("Running", 1), finished),
            Some(results_status(results_running(), false)),
        ));
        assert!(matches!(
            results_settled_state(&failed_step, NOW),
            ExecState::Failed {
                exit_code: Some(1),
                class: FailureClass::Step,
                ..
            }
        ));
        let no_sidecar = with_grace(step_finished_at(plain_pod("Running", 0), finished));
        assert_eq!(results_settled_state(&no_sidecar, NOW), ExecState::Running);

        // A drain seen to finish is unaffected by the clock: its verdict and
        // its failure (if any) are the sidecar's own.
        let delivered = with_grace(with_results_sidecar(
            step_finished_at(plain_pod("Succeeded", 0), finished),
            Some(results_status(results_terminated(0), false)),
        ));
        assert_eq!(results_settled_state(&delivered, NOW), ExecState::Succeeded);
        assert_eq!(pod_results_delivery_failure(&delivered, NOW), None);
    }

    /// Only `Succeeded` is withheld: a failed Pod owes no results the engine
    /// reads, so `Failed` passes through verbatim even mid-drain.
    #[test]
    fn a_failed_pod_is_never_withheld_for_results() {
        let pod = with_results_sidecar(
            plain_pod("Failed", 2),
            Some(results_status(results_running(), false)),
        );
        let state = results_settled_state(&pod, NOW);
        assert_eq!(state, pod_state(&pod));
        assert!(matches!(state, ExecState::Failed { .. }), "{state:?}");
    }

    /// Workspace Pod (`settled_state`): the workspace settle finished (egress
    /// barrier terminated, root and artifact index recorded) but the results
    /// sidecar still drains → `Running`; once it terminated → `Succeeded`.
    #[test]
    fn a_workspace_pod_withholds_succeeded_until_the_results_drain_finished() {
        let draining = with_results_sidecar(
            settling_pod("Succeeded", 0, false, true),
            Some(results_status(results_running(), false)),
        );
        assert_eq!(settled_state(&draining, true, NOW), ExecState::Running);
        let done = with_results_sidecar(
            settling_pod("Succeeded", 0, false, true),
            Some(results_status(results_terminated(0), false)),
        );
        assert_eq!(settled_state(&done, true, NOW), ExecState::Succeeded);
    }

    /// Review safety S1: the bound compares the control plane's clock with
    /// the node's `finishedAt`, which Kubernetes does not keep in step. A node
    /// a couple of minutes behind must not release a healthy drain: the slack
    /// past the grace absorbs a skew of minutes, not of one.
    #[test]
    fn a_results_drain_bound_absorbs_minutes_of_node_clock_skew() {
        let finished = NOW - 10_000;
        let mut pod = with_results_sidecar(
            step_finished_at(plain_pod("Running", 0), finished),
            Some(results_status(results_running(), false)),
        );
        pod.spec.as_mut().unwrap().termination_grace_period_seconds = Some(30);
        // The node's clock runs 4 minutes behind: the control plane sees the
        // exit as 30 s grace + 240 s skew old while the drain is healthy.
        assert_eq!(
            results_settled_state(&pod, finished + 30 + 240),
            ExecState::Running,
            "a skewed node clock must not release a draining verdict"
        );
    }

    /// Review safety S5: a broken (pre-epoch) wall clock fails CLOSED — no
    /// drain is ever overdue on it, so `Succeeded` stays withheld while the
    /// results are in flight (it used to read as the far future, releasing
    /// every drain at once).
    #[test]
    fn a_broken_clock_never_makes_a_results_drain_overdue() {
        let broken = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        let now = unix_secs(broken);
        let pod = with_results_sidecar(
            step_finished_at(plain_pod("Running", 0), NOW - 100_000),
            Some(results_status(results_running(), false)),
        );
        assert_eq!(results_settled_state(&pod, now), ExecState::Running);
        assert_eq!(pod_results_delivery_failure(&pod, now), None);
        let succeeded = with_results_sidecar(
            step_finished_at(plain_pod("Succeeded", 0), NOW - 100_000),
            Some(results_status(results_running(), false)),
        );
        assert_eq!(results_settled_state(&succeeded, now), ExecState::Running);
    }

    /// git-bug 4855bb0: a broken (pre-epoch) wall clock fails CLOSED for the
    /// Pod's own deadline too — it reads as the earliest instant, so a Pod
    /// that started long ago is not taken to have outlived its
    /// `activeDeadlineSeconds` (it used to read as the far future, turning
    /// every failure into a Timeout), and the subtraction from `i64::MIN`
    /// must not overflow.
    #[test]
    fn a_broken_clock_never_makes_a_pod_outlive_its_deadline() {
        let mut pod = plain_pod("Failed", 137);
        pod.spec.as_mut().unwrap().active_deadline_seconds = Some(120);
        pod.status.as_mut().unwrap().start_time =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                k8s_openapi::jiff::Timestamp::from_second(NOW - 100_000).unwrap(),
            ));
        let broken = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        assert!(!outlived_deadline(&pod, unix_secs(broken)));
        assert!(outlived_deadline(&pod, NOW));
        assert!(!outlived_deadline(&pod, NOW - 100_000 + 119));
    }

    /// Review correctness F5: the kubelet stops a finished Pod's native
    /// sidecars in reverse declaration order, and the results egress is
    /// declared before the workspace egress — so the results sidecar only
    /// starts draining once the workspace settle has ended, which may take
    /// most of its long grace. The bound runs from THAT, not from the step's
    /// exit, so a long settle cannot use up the results drain's bound.
    #[test]
    fn a_long_workspace_settle_does_not_use_up_the_results_drain_bound() {
        use k8s_openapi::api::core::v1::ContainerState;
        let finished = NOW - 10_000;
        let grace = 600;
        let settled_at = finished + 500;
        let pod = || {
            // Declared order as `build_pod` makes it: results egress, then the
            // workspace egress.
            let mut pod = step_finished_at(settling_pod("Running", 0, false, true), finished);
            let spec = pod.spec.as_mut().unwrap();
            spec.termination_grace_period_seconds = Some(grace);
            spec.init_containers.as_mut().unwrap().insert(
                0,
                Container {
                    name: RESULTS_EGRESS_CONTAINER.to_string(),
                    restart_policy: Some("Always".to_string()),
                    ..Default::default()
                },
            );
            let statuses = pod
                .status
                .as_mut()
                .unwrap()
                .init_container_statuses
                .as_mut()
                .unwrap();
            let egress = statuses
                .iter_mut()
                .find(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
                .unwrap();
            egress.state = Some(ContainerState {
                terminated: Some(k8s_openapi::api::core::v1::ContainerStateTerminated {
                    exit_code: 0,
                    finished_at: Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                        k8s_openapi::jiff::Timestamp::from_second(settled_at).unwrap(),
                    )),
                    ..Default::default()
                }),
                ..Default::default()
            });
            statuses.push(results_status(results_running(), false));
            pod
        };
        let bound = grace + RESULTS_DRAIN_SLACK_SECS;
        // Past the step's exit + bound, but the drain began only when the
        // workspace settle ended: still withheld.
        assert_eq!(
            settled_state(&pod(), true, finished + bound),
            ExecState::Running,
            "the results drain's bound runs from the settle's end"
        );
        assert_eq!(
            settled_state(&pod(), true, settled_at + bound - 1),
            ExecState::Running
        );
        assert_eq!(
            settled_state(&pod(), true, settled_at + bound),
            ExecState::Succeeded
        );
        // While the workspace egress has not stopped, the results sidecar has
        // not begun to drain: no drain bound — only the sidecar reporting
        // ceiling (red team R3), the step's exit + grace + slack, by which a
        // live kubelet has reported every sidecar.
        let mut settling = pod();
        settling
            .status
            .as_mut()
            .unwrap()
            .init_container_statuses
            .as_mut()
            .unwrap()
            .iter_mut()
            .find(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
            .unwrap()
            .state = Some(results_running());
        assert_eq!(
            results_settled_state(&settling, finished + bound - 1),
            ExecState::Running
        );
        assert_eq!(
            results_settled_state(&settling, finished + bound),
            ExecState::Succeeded,
            "past the ceiling a frozen workspace egress no longer removes the bound"
        );
    }

    /// Red team R3 on git-bug f02588d: the default path. A workspace Pod on a
    /// lost node shows its workspace egress frozen at `running` forever (and
    /// its results sidecar never signalled). Within the sidecar reporting
    /// ceiling that is a settle in flight — withheld; past it, it is a lost
    /// node: with no root recorded the verdict is the existing "workspace
    /// snapshot lost" infra failure (auto-retried), not a hang until the
    /// step's timeout (`Timeout`, never retried).
    #[test]
    fn a_frozen_workspace_egress_past_the_ceiling_is_a_lost_snapshot() {
        let finished = NOW - 10_000;
        let grace = 600;
        let bound = grace + RESULTS_DRAIN_SLACK_SECS;
        let frozen = |snapshotted: bool| {
            let mut pod = with_results_sidecar(
                step_finished_at(
                    settling_pod_with("Running", 0, true, true, snapshotted),
                    finished,
                ),
                Some(results_status(results_running(), false)),
            );
            pod.spec.as_mut().unwrap().termination_grace_period_seconds = Some(grace);
            pod
        };
        // Inside the ceiling: still settling.
        assert_eq!(
            settled_state(&frozen(false), true, finished + bound - 1),
            ExecState::Running
        );
        // Past it, no root: the snapshot is lost — retried infra, not a hang.
        match settled_state(&frozen(false), true, finished + bound) {
            ExecState::Failed {
                exit_code: None,
                class:
                    FailureClass::Infra {
                        never_started: false,
                    },
                cause: Some(cause),
            } => assert!(cause.contains("workspace snapshot lost"), "{cause}"),
            other => panic!("expected the lost-snapshot infra failure, got {other:?}"),
        }
        // Past it with the root recorded: the snapshot is durable, so the
        // step's exit 0 stands.
        assert_eq!(
            settled_state(&frozen(true), true, finished + bound),
            ExecState::Succeeded
        );
        // A broken clock never reaches the ceiling (fail closed: withheld).
        assert_eq!(
            settled_state(&frozen(false), true, i64::MIN),
            ExecState::Running
        );
        // Without a results sidecar at all, the same.
        let mut bare =
            step_finished_at(settling_pod_with("Running", 0, true, true, false), finished);
        bare.spec.as_mut().unwrap().termination_grace_period_seconds = Some(grace);
        assert_eq!(
            settled_state(&bare, true, finished + bound - 1),
            ExecState::Running
        );
        assert!(matches!(
            settled_state(&bare, true, finished + bound),
            ExecState::Failed { .. }
        ));
    }

    // ------------------------------------------------------------------
    // ADR-0064 control-plane half (ticket 4cf03d7): a failed Depot drain is
    // Transient — bounded by TIME — and then EvidenceLost. Pure over
    // (first_failure_ms, now_ms): the interleavings are constructed,
    // never scheduled (this repo's concurrency-test lesson).
    // ------------------------------------------------------------------

    /// A transient failure inside the 5-minute window keeps re-driving — both
    /// on the FIRST failure (no anchor yet: the caller records it) and while
    /// the anchored clock is still young. Kills the inverted-default mutation
    /// (escalating on the first blip would fail an Attempt on every Depot
    /// hiccup and every routine rollout).
    #[test]
    fn a_transient_drain_failure_within_the_window_re_drives() {
        let now = 10 * 60 * 1000;
        assert_eq!(drain_failure_verdict(None, now), DrainVerdict::Transient);
        // Exactly at the bound is still transient ("past 5 minutes", not "at").
        assert_eq!(
            drain_failure_verdict(Some(now - WS_DRAIN_ESCALATION_MS), now),
            DrainVerdict::Transient
        );
        assert_eq!(
            drain_failure_verdict(Some(now - WS_DRAIN_ESCALATION_MS + 1), now),
            DrainVerdict::Transient
        );
    }

    /// Past the window the verdict is EvidenceLost (the caller carries the
    /// LAST cause). Kills the mutation that removes the time bound (a Depot
    /// outage would then grind transiently until the step budget expired —
    /// exactly the illegible timeout 4cf03d7 forbids) and the `<`/`>` flip.
    #[test]
    fn a_transient_drain_failure_past_the_window_is_evidence_lost() {
        let now = 60 * 60 * 1000;
        assert_eq!(
            drain_failure_verdict(Some(now - WS_DRAIN_ESCALATION_MS - 1), now),
            DrainVerdict::EvidenceLost
        );
        // A clock skewed into the future must not underflow into escalation.
        assert_eq!(
            drain_failure_verdict(Some(now + 1_000), now),
            DrainVerdict::Transient
        );
    }

    // ------------------------------------------------------------------
    // Ticket 66c93be: anchor SELECTION. When the durable annotation anchor
    // can be neither read nor written on EVERY poll (revoked patch RBAC, a
    // broken admission webhook), `drain_failure_verdict` must not be starved
    // of an anchor forever — the in-process fallback map supplies one.
    // Pure over (annotation_result, map): the outage is constructed, never
    // scheduled.
    // ------------------------------------------------------------------

    /// (1) The annotation anchor is usable → it is authoritative: used
    /// verbatim, never seeded into or promoted from the fallback map — a
    /// stale in-memory entry must not be trusted over the durable clock, and
    /// a healthy path must not grow the map. The stray PRUNE still runs on
    /// this path (it runs on every invocation): a stray seeded during an RBAC
    /// outage must not survive the process lifetime just because the
    /// annotation path handles every failure after the heal. Kills the
    /// mutation that consults the fallback unconditionally (a pre-RBAC-fix
    /// stale entry would then escalate a healthy drain) and the one that
    /// prunes only on a fallback insert.
    #[test]
    fn a_usable_annotation_anchor_wins_and_is_never_seeded_into_the_fallback_map() {
        let mut map = std::collections::HashMap::new();
        map.insert("pod-a".to_string(), 111_i64);
        let now = 100 * 60 * 1000;
        // A stray from a healed outage, older than 2x the window.
        map.insert(
            "pod-stray-stale".to_string(),
            now - 2 * WS_DRAIN_ESCALATION_MS - 1,
        );
        let (first, anchor_err) = select_drain_anchor(Ok(5_000), &mut map, "pod-a", now);
        assert_eq!(
            first, 5_000,
            "the durable annotation anchor is authoritative"
        );
        assert_eq!(anchor_err, None, "no anchor failure to report");
        assert_eq!(
            map.get("pod-a"),
            Some(&111),
            "the current key's entry is neither promoted nor re-seeded"
        );
        assert!(
            !map.contains_key("pod-stray-stale"),
            "the stray prune runs on the annotation path too — after RBAC heals, \
             no fallback insert ever happens again to trigger it"
        );
    }

    /// (2) Annotation unwritable, map empty → the fallback seeds itself with
    /// `now` and the verdict is Transient (the outage clock STARTS, it does
    /// not fire). Kills the mutation that drops the whole fallback (the
    /// verdict would still be Transient here, but nothing would be seeded —
    /// which is what leaves case (3) Transient forever).
    #[test]
    fn an_unwritable_anchor_seeds_the_fallback_clock_and_stays_transient() {
        let mut map = std::collections::HashMap::new();
        let now = 10 * 60 * 1000;
        let (first, anchor_err) =
            select_drain_anchor(Err("patch denied".into()), &mut map, "pod-a", now);
        assert_eq!(first, now, "first fallback observation anchors at now");
        assert_eq!(anchor_err.as_deref(), Some("patch denied"));
        assert_eq!(map.get("pod-a"), Some(&now), "the clock is now seeded");
        assert_eq!(
            drain_failure_verdict(Some(first), now),
            DrainVerdict::Transient,
            "the first observed failure never escalates"
        );
    }

    /// (3) Annotation unwritable on every poll, fallback entry older than the
    /// window → EvidenceLost, and the cause names BOTH failures (the drain's
    /// own AND the anchor write's). Kills two mutations by name:
    /// - drop the fallback entirely → `first_failure_ms` is None on every
    ///   poll and this case stays Transient forever (the step-budget-timeout
    ///   disguise 4cf03d7 forbids);
    /// - drop insert-if-absent (always overwrite with `now`) → the clock
    ///   restarts on every poll and never ages past the window, so this case
    ///   ALSO never escalates.
    #[test]
    fn a_fallback_clock_past_the_window_escalates_naming_both_failures() {
        let mut map = std::collections::HashMap::new();
        let seeded = 10 * 60 * 1000_i64;
        map.insert("pod-a".to_string(), seeded);
        let now = seeded + WS_DRAIN_ESCALATION_MS + 1;
        let (first, anchor_err) =
            select_drain_anchor(Err("patch denied".into()), &mut map, "pod-a", now);
        assert_eq!(
            first, seeded,
            "insert-if-absent: the ORIGINAL fallback clock is observed, never restarted"
        );
        assert_eq!(
            drain_failure_verdict(Some(first), now),
            DrainVerdict::EvidenceLost,
            "past the window the fallback clock escalates"
        );
        let cause = evidence_lost_cause("flush: depot unreachable".to_string(), anchor_err);
        assert!(
            cause.contains("flush: depot unreachable"),
            "the drain failure itself is named: {cause}"
        );
        assert!(
            cause.contains("failure anchor could not be recorded on the Pod")
                && cause.contains("patch denied"),
            "the anchor-write failure is named too: {cause}"
        );
    }

    /// The unbounded-growth cap: a fallback insert prunes OTHER entries older
    /// than 2× the window (strays from paths that reached neither success nor
    /// escalation), but never the current key — its clock may legally be old
    /// at the moment it is being read. Kills the mutation that prunes before
    /// the insert-if-absent read (the current key's old clock would be
    /// dropped and re-seeded, restarting it).
    #[test]
    fn a_fallback_insert_prunes_stale_strays_but_never_the_current_key() {
        let mut map = std::collections::HashMap::new();
        let now = 100 * 60 * 1000_i64;
        let stale = now - 2 * WS_DRAIN_ESCALATION_MS - 1;
        let fresh = now - WS_DRAIN_ESCALATION_MS;
        map.insert("pod-stray-stale".to_string(), stale);
        map.insert("pod-stray-fresh".to_string(), fresh);
        map.insert("pod-a".to_string(), stale);
        let (first, _) = select_drain_anchor(Err("patch denied".into()), &mut map, "pod-a", now);
        assert_eq!(
            first, stale,
            "the current key survives the prune, however old"
        );
        assert!(
            !map.contains_key("pod-stray-stale"),
            "a stray older than 2x the window is pruned"
        );
        assert_eq!(
            map.get("pod-stray-fresh"),
            Some(&fresh),
            "a stray still inside 2x the window is kept"
        );
    }

    // ------------------------------------------------------------------
    // ADR-0061 part 4 (s4): an Attempt is not `Succeeded` until its Workspace
    // Snapshot is durable.
    // ------------------------------------------------------------------

    /// The load-bearing case, and the one ADR-0061 part 4 is written about: on spot
    /// a node vanishes between "the Step exited 0" and "its evidence is safe".
    ///
    /// The pre-existing withholding rule reasons from a **proxy** — the egress
    /// sidecar is still running, therefore the settle is in flight — and that proxy
    /// is only sound for the way `drive_workspace` *releases* the sidecar. A node
    /// that disappears, or a 600 s termination grace that expires and SIGKILLs a
    /// sidecar deliberately ignoring SIGTERM, terminates it with no root recorded.
    /// The proxy then says "settled" while the product is absent, and `Succeeded`
    /// would be a claim the durable record cannot back: the step goes green with no
    /// evidence, and the engine will not catch it (on `Succeeded` it records
    /// `output()` *if `Some`* and finalises either way).
    #[test]
    fn succeeded_is_refused_when_the_snapshot_was_lost_with_the_pod() {
        // Step exited 0, sidecar gone, NO workspace root ⇒ the snapshot is gone.
        let lost = settling_pod_with("Succeeded", 0, false, true, false);
        assert!(workspace_snapshot_lost(&lost, NOW));
        match settled_state(&lost, true, NOW) {
            ExecState::Failed {
                exit_code: None,
                // The process RAN, so a side effect is possible: the retry is the
                // at-least-once kind (CONTEXT.md §2), not "safe, it never started".
                class:
                    FailureClass::Infra {
                        never_started: false,
                    },
                cause: Some(cause),
            } => assert!(
                cause.contains("workspace snapshot lost"),
                "the verdict must carry a legible cause (4cf03d7), got: {cause}"
            ),
            other => panic!(
                "green with no evidence is the one verdict this product may not \
                 issue — got {other:?}"
            ),
        }

        // The same Pod WITH the root recorded is the ordinary green path.
        let settled = settling_pod_with("Succeeded", 0, false, true, true);
        assert!(!workspace_snapshot_lost(&settled, NOW));
        assert_eq!(settled_state(&settled, true, NOW), ExecState::Succeeded);
    }

    /// It must not become a way to hang a Run either. While the sidecar is alive
    /// the FIRST rule still applies — withhold as `Running`, because the drain is
    /// genuinely in flight and the next poll drives it — and the failure verdict is
    /// reached only once the sidecar is gone, i.e. once the snapshot provably
    /// cannot appear. Withholding is bounded by `activeDeadlineSeconds` on the Pod
    /// and by the engine's timeout backstop; this rule is bounded by the sidecar's
    /// life.
    #[test]
    fn a_drain_still_in_flight_is_withheld_not_failed() {
        let draining = settling_pod_with("Succeeded", 0, true, false, false);
        assert_eq!(
            settled_state(&draining, true, NOW),
            ExecState::Running,
            "the drain has not run yet — this is not a lost snapshot, it is a pending one"
        );
    }

    /// A **failed** step owes no snapshot: `drive_workspace` snapshots successful
    /// steps only, because a failed step's workspace is not an output. Its
    /// artifacts ARE owed, and that is `artifact_harvest_owed`'s rule — this one
    /// must not reclassify a step's own failure as infra, which would burn the
    /// infra retry budget and mislabel a developer's broken build as an operator
    /// problem.
    #[test]
    fn a_failed_step_owes_no_snapshot() {
        let failed = settling_pod_with("Failed", 1, false, true, false);
        assert!(!workspace_snapshot_lost(&failed, NOW));
        assert_eq!(
            settled_state(&failed, true, NOW),
            ExecState::Failed {
                exit_code: Some(1),
                class: FailureClass::Step,
                cause: None,
            }
        );
    }

    /// A non-workspace Pod (no CAS wired when it was built, so no egress barrier in
    /// its spec) has no snapshot to owe and must pass through untouched. Derived
    /// from the SPEC rather than an annotation — a control-plane restart has no
    /// in-memory state, and an annotation whose presence means one thing and whose
    /// emptiness means another is the conflation git-bug 7f05f39 was about.
    #[test]
    fn a_non_workspace_pod_owes_no_snapshot() {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateTerminated, ContainerStatus, PodStatus,
        };
        let pod = Pod {
            spec: Some(PodSpec {
                containers: vec![Container {
                    name: STEP_CONTAINER.to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            status: Some(PodStatus {
                phase: Some("Succeeded".into()),
                container_statuses: Some(vec![ContainerStatus {
                    name: STEP_CONTAINER.into(),
                    state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            exit_code: 0,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!is_workspace_pod(&pod));
        assert!(!workspace_snapshot_lost(&pod, NOW));
        assert_eq!(settled_state(&pod, false, NOW), ExecState::Succeeded);
    }

    /// An EMPTY workspace still has a root — the empty tree's hash — so a step that
    /// produced nothing is `Succeeded`, not "snapshot lost". The distinction is
    /// between *no annotation* and *an annotation naming an empty tree*, and only
    /// the first is a lost snapshot.
    #[test]
    fn an_empty_but_recorded_snapshot_is_not_a_lost_one() {
        let mut pod = settling_pod_with("Succeeded", 0, false, true, false);
        pod.metadata.annotations.as_mut().unwrap().insert(
            ANNOTATION_WS_ROOT.to_string(),
            // Whatever `ingest` returns for an empty directory: still a root.
            "e".repeat(64),
        );
        assert!(!workspace_snapshot_lost(&pod, NOW));
        assert_eq!(settled_state(&pod, true, NOW), ExecState::Succeeded);

        // …whereas an EMPTY-STRING annotation is not a root and must not pass. The
        // annotation is only ever written from a real `Snapshot.root`, so this is
        // belt-and-braces against a future writer that "clears" it.
        pod.metadata
            .annotations
            .as_mut()
            .unwrap()
            .insert(ANNOTATION_WS_ROOT.to_string(), String::new());
        assert!(workspace_snapshot_lost(&pod, NOW));
    }

    /// A platform verdict about a green-looking Pod must not be reclassified. If
    /// the Pod reports `Failed`/`DeadlineExceeded`, that is the verdict — the
    /// snapshot rule only ever intercepts `Succeeded`, so a wedged drain that runs
    /// the Pod past its `activeDeadlineSeconds` surfaces as `Timeout` (which is
    /// bounded and honest) rather than as this rule's infra failure.
    #[test]
    fn the_snapshot_rule_only_intercepts_succeeded() {
        let mut pod = settling_pod_with("Failed", 137, false, true, false);
        pod.status.as_mut().unwrap().reason = Some("DeadlineExceeded".into());
        assert_eq!(
            settled_state(&pod, true, NOW),
            ExecState::Failed {
                exit_code: Some(137),
                class: FailureClass::Timeout,
                cause: Some("DeadlineExceeded".into()),
            },
            "a wedged drain that outlives the step deadline is a Timeout, not a lost \
             snapshot — and never a Succeeded"
        );
    }

    /// a28a173: the same barrier now covers the step's OWN failure verdict —
    /// otherwise the failed attempt's artifacts (the JUnit XML, the crash log) are
    /// uploaded and never indexed, because the scheduler reads `artifacts()` off
    /// the terminal verdict exactly once. It is withheld only while the harvest is
    /// genuinely owed, so a wedged sidecar can never hide a verdict we already
    /// know — and the class is always the step's own, never the harvest's.
    #[test]
    fn a_step_failure_is_withheld_only_while_its_artifact_harvest_is_owed() {
        let failed = ExecState::Failed {
            exit_code: Some(1),
            class: FailureClass::Step,
            cause: None,
        };
        // Step exited 1, index not yet on the Pod -> withhold, or the evidence
        // is uploaded-but-unindexed forever.
        assert_eq!(
            settled_state(&settling_pod("Failed", 1, true, false), true, NOW),
            ExecState::Running,
            "reporting Failed here loses the failed attempt's artifact index"
        );
        // Index recorded -> report the failure at once; do not wait on the drain.
        assert_eq!(
            settled_state(&settling_pod("Failed", 1, true, true), true, NOW),
            failed,
            "the harvest landed — a still-draining sidecar must not hide the verdict"
        );
        assert_eq!(
            settled_state(&settling_pod("Failed", 1, false, true), true, NOW),
            failed
        );
        // No artifact store wired -> nothing is ever owed, nothing is withheld.
        assert_eq!(
            settled_state(&settling_pod("Failed", 1, true, false), false, NOW),
            failed
        );
    }

    /// a28a173: only the step's own verdict participates in the harvest barrier.
    /// An infra/timeout/config failure is the platform's verdict about a step that
    /// may never have produced anything, and masking it as Running would burn the
    /// step's timeout and re-classify the failure. It passes through verbatim even
    /// with the sidecar running and the harvest owed.
    #[test]
    fn a_platform_failure_is_never_masked_by_the_harvest_barrier() {
        let mut pod = settling_pod("Failed", 137, true, false);
        pod.status.as_mut().unwrap().reason = Some("DeadlineExceeded".into());
        assert!(
            artifact_harvest_owed(&pod, true),
            "precondition: the harvest is outstanding"
        );
        assert_eq!(
            settled_state(&pod, true, NOW),
            ExecState::Failed {
                exit_code: Some(137),
                class: FailureClass::Timeout,
                cause: Some("DeadlineExceeded".into()),
            },
            "a timeout must not be withheld as Running"
        );
    }

    /// 98ea804 + a28a173: the harvest is owed until its index is durably ON the
    /// Pod — which is what lets a failed harvest be retried (transiently, holding
    /// the barrier) instead of releasing the sidecar with the blobs uploaded and
    /// nothing indexed, and what makes a completed harvest once-only across
    /// re-polls. It is owed for EVERY terminated step, not just the green ones.
    #[test]
    fn the_artifact_harvest_is_owed_until_its_index_is_recorded() {
        assert!(
            artifact_harvest_owed(&settling_pod("Succeeded", 0, true, false), true),
            "no index recorded yet — the barrier still owes a harvest"
        );
        assert!(
            !artifact_harvest_owed(&settling_pod("Succeeded", 0, true, true), true),
            "index recorded — a re-poll must not re-harvest (once-only)"
        );
        assert!(
            artifact_harvest_owed(&settling_pod("Failed", 1, true, false), true),
            "a failed step's artifacts are evidence — often THE evidence (a28a173)"
        );
        assert!(
            !artifact_harvest_owed(&settling_pod("Failed", 1, true, true), true),
            "index recorded — a failed step's harvest is once-only too"
        );
        assert!(
            !artifact_harvest_owed(&settling_pod("Running", 0, true, false), false),
            "no artifact store wired — nothing is ever owed"
        );
    }

    #[test]
    fn build_pod_workspace_machinery_shape() {
        let step = step_with_attempt("run-1", "build", "a1");
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-a".into(), "tree-b".into()];
        let fetch = sample_fetch();
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );

        // The input roots ride on the Pod as evidence of what it was fed.
        assert_eq!(
            pod.metadata.annotations.as_ref().unwrap()["scarab.io/workspace-inputs"],
            "tree-a,tree-b"
        );
        let ps = pod.spec.as_ref().unwrap();
        // /workspace + the control handshake dir are emptyDirs.
        let vols: Vec<_> = ps
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        assert!(
            vols.contains(&"scarab-workspace") && vols.contains(&"scarab-ctl"),
            "{vols:?}"
        );
        // The init container FETCHES (ADR-0061 s3-feed) — no marker, no wait loop.
        // The egress sidecar (restartPolicy Always) still holds the Pod for the
        // drain — `scarab-wsfetch hold` since s3-drain, not a busybox loop.
        let inits = ps.init_containers.as_ref().unwrap();
        let init = inits
            .iter()
            .find(|c| c.name == WORKSPACE_INIT_CONTAINER)
            .unwrap();
        assert!(
            init.command.is_none(),
            "the fetcher image's entrypoint IS the fetcher; there is nothing to script"
        );
        let egress = inits
            .iter()
            .find(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
            .unwrap();
        assert_eq!(egress.restart_policy.as_deref(), Some("Always"));
        assert_eq!(
            egress.command.as_deref(),
            Some(&["scarab-wsfetch".to_string(), "hold".to_string()][..]),
            "the barrier is the helper's own `hold` — a `sh` loop here is the \
             busybox doorstop reviving"
        );
        // Nothing anywhere in the Pod still waits on the deleted feed marker.
        let rendered = serde_json::to_string(&pod).unwrap();
        assert!(
            !rendered.contains("init-done"),
            "the init-done marker and its wait loop are deleted, not merely unused"
        );
        // The step runs IN the workspace, which is writable via the workspace group.
        assert_eq!(ps.containers[0].working_dir.as_deref(), Some("/workspace"));
        assert_eq!(ps.security_context.as_ref().unwrap().fs_group, Some(65532));
        assert_eq!(ps.termination_grace_period_seconds, Some(600));

        // No inputs => NO init container at all. The busybox doorstop that used to
        // run `exit 0` here existed only to be a barrier, and there is no barrier.
        let mut spec = busybox();
        spec.workspace_inputs = vec![];
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let inits = pod.spec.as_ref().unwrap().init_containers.clone().unwrap();
        assert!(
            !inits.iter().any(|c| c.name == WORKSPACE_INIT_CONTAINER),
            "a step with nothing to fetch must not pay for a container"
        );

        // workspace=false => none of the machinery appears (unchanged shape).
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        assert!(pod.metadata.annotations.is_none());
        assert!(pod.spec.as_ref().unwrap().init_containers.is_none());
    }

    /// e10cf7e: the release command and the sidecar's wait must name the SAME
    /// marker file. The release is issued from three places through one
    /// helper (`release_egress_sidecar`): drive_workspace's settle, and
    /// poll's terminal OutputContract / EvidenceLost arms — which previously
    /// bailed without releasing and stranded the SIGTERM-proof sidecar (Pod
    /// phase-Running forever).
    ///
    /// Since ADR-0061 s3-drain the wait side is `scarab-wsfetch hold`, whose
    /// marker path (`/scarab-ctl/egress-done`) is compiled into the HELPER
    /// binary — so the agreement is cross-crate and only THIS side's spelling
    /// is assertable in-process. The literal below is therefore load-bearing:
    /// it must match the helper's `hold`, and moving either side breaks this
    /// test rather than silently stranding Pods. The live tier proves the
    /// pair end-to-end.
    #[test]
    fn egress_release_touches_the_marker_the_sidecar_waits_on() {
        let cmd = egress_release_cmd();
        let marker = egress_done_marker();
        assert_eq!(cmd, format!("touch {marker}"), "release is a bare touch");
        assert_eq!(
            marker, "/scarab-ctl/egress-done",
            "this exact path is compiled into `scarab-wsfetch hold`; renaming \
             it here without the helper strands every workspace Pod"
        );
        assert!(
            marker.starts_with(CTL_MOUNT_PATH),
            "the marker must live on the control handshake mount the exec \
             container actually has: {marker}"
        );
        // And the rendered sidecar really is the helper's hold (the command
        // that watches that compiled-in path), on the control mount.
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let inits = pod.spec.as_ref().unwrap().init_containers.clone().unwrap();
        let egress = inits
            .iter()
            .find(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
            .expect("workspace pods carry the egress sidecar");
        assert_eq!(
            egress.command.as_deref(),
            Some(&["scarab-wsfetch".to_string(), "hold".to_string()][..])
        );
        assert!(
            egress
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .any(|m| m.name == CTL_VOLUME),
            "hold watches a path on the control mount; without the mount the \
             release can never land"
        );
    }

    // ---- ADR-0061 s3-drain: the egress helper container's shape. ----------

    /// The workspace Pod a drain-shape assertion needs: workspace flow on,
    /// NO inputs (the shape that used to skip the token machinery entirely),
    /// built against `sample_fetch`.
    fn drain_shape_pod() -> Pod {
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        )
    }

    fn egress_of(pod: &Pod) -> Container {
        pod.spec
            .as_ref()
            .unwrap()
            .init_containers
            .as_ref()
            .unwrap()
            .iter()
            .find(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
            .expect("workspace pods carry the egress helper")
            .clone()
    }

    /// Kills the busybox revival: the egress container must be the SAME image
    /// (and knob) as the fetcher — `workspace.fetcherImage` /
    /// `SCARAB_WSFETCH_IMAGE` — because the control plane execs
    /// `scarab-wsfetch drain` in it, and a busybox has no helper (exit 127 =
    /// fatal config, by design, but the right outcome is not building such a
    /// Pod at all).
    #[test]
    fn the_egress_container_is_the_wsfetch_image_one_knob_with_the_fetcher() {
        let egress = egress_of(&drain_shape_pod());
        assert_eq!(
            egress.image.as_deref(),
            Some("ghcr.io/acme/scarab-wsfetch:test"),
            "egress image must be the fetcher image, not a second knob and \
             never busybox"
        );
        // The drain dials the Depot with the same env pair the fetch mode
        // reads — losing either silently breaks every drain into the
        // transient loop.
        let env = egress.env.as_ref().unwrap();
        let get = |k: &str| {
            env.iter()
                .find(|e| e.name == k)
                .and_then(|e| e.value.clone())
        };
        assert_eq!(
            get("SCARAB_WORKSPACE_URL").as_deref(),
            Some("http://scarab-workspace")
        );
        assert_eq!(
            get("SCARAB_WORKSPACE_TOKEN_FILE").as_deref(),
            Some("/scarab/secrets/workspace-token")
        );
    }

    /// Kills the uid-drop regression (red-team B3): the wsfetch image defaults
    /// to uid 65532, and an egress helper running as 65532 silently LOSES any
    /// file a `run_as_root` step left 0600 — the drain has always read as root
    /// (the busybox barrier ran as root), so the pin is the privilege being
    /// kept, not added. And no capability drop: uid 0 reads other-uid files
    /// via DAC capabilities, which `drop: ALL` would remove.
    #[test]
    fn the_egress_helper_pins_root_and_keeps_dac() {
        let egress = egress_of(&drain_shape_pod());
        let sc = egress
            .security_context
            .as_ref()
            .expect("pinned, not defaulted");
        assert_eq!(
            sc.run_as_user,
            Some(0),
            "root-read is the drain's privilege"
        );
        assert_eq!(sc.run_as_non_root, Some(false));
        assert!(
            sc.capabilities.is_none(),
            "dropping capabilities here would strip DAC_OVERRIDE and make \
             0600 files vanish from snapshots"
        );
    }

    /// Ticket 16a7768 item 1: the operator's helper resources land on BOTH
    /// wsfetch containers (fetch init + egress hold/drain) as
    /// requests==limits, and the memory limit derives the transfer byte
    /// budget env (HALF the limit) on both — one knob, so the k8s bound and
    /// the client's in-flight byte cap cannot be raised apart.
    #[test]
    fn helper_resources_land_on_both_wsfetch_containers_with_a_derived_budget() {
        let step = step_with_attempt("run-1", "build", "a1");
        let mut fetch = sample_fetch();
        fetch.helper_resources = scarab_pipeline::Resources {
            cpu_millis: Some(500),
            memory_mib: Some(512),
        };
        let mut spec = busybox();
        // An input, so the FETCH init container exists too.
        spec.workspace_inputs = vec!["root-a".into()];
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let inits = pod.spec.as_ref().unwrap().init_containers.as_ref().unwrap();
        for name in [WORKSPACE_INIT_CONTAINER, WORKSPACE_EGRESS_CONTAINER] {
            let c = inits
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("{name} must exist"));
            let res = c
                .resources
                .as_ref()
                .unwrap_or_else(|| panic!("{name} must carry the helper resources"));
            for map in [res.requests.as_ref().unwrap(), res.limits.as_ref().unwrap()] {
                assert_eq!(map.get("memory"), Some(&Quantity("512Mi".into())), "{name}");
                assert_eq!(map.get("cpu"), Some(&Quantity("500m".into())), "{name}");
            }
            let budget = c
                .env
                .as_ref()
                .unwrap()
                .iter()
                .find(|e| e.name == scarab_workspace_client::TRANSFER_BYTE_BUDGET_ENV)
                .unwrap_or_else(|| panic!("{name} must carry the derived byte budget"));
            assert_eq!(
                budget.value.as_deref(),
                Some("268435456"),
                "{name}: the budget is HALF the 512Mi limit, in bytes"
            );
        }
    }

    /// Ticket e140121: the step's RESOLVED timeout — the number
    /// `activeDeadlineSeconds` adds to the provisioning deadline — rides BOTH
    /// wsfetch containers as
    /// `SCARAB_WORKSPACE_STEP_TIMEOUT_SECS`, sizing their in-Pod retry
    /// windows as a fraction of the deadline they run under. Mutation
    /// killed: stamping the operator default while the spec declares its
    /// own `timeout:` (the window would stop tracking the step's budget),
    /// or stamping only one container (the drain's window would fall back
    /// to the 300s skew default silently).
    #[test]
    fn the_resolved_step_timeout_rides_both_wsfetch_containers() {
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let mut spec = busybox();
        spec.workspace_inputs = vec!["root-a".into()];
        spec.timeout_seconds = Some(120);
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let ps = pod.spec.as_ref().unwrap();
        assert_eq!(
            ps.active_deadline_seconds,
            Some(i64::from(120 + scarab_engine::PROVISIONING_DEADLINE_SECS)),
            "the Pod deadline adds the provisioning deadline; the wsfetch windows do not"
        );
        let inits = ps.init_containers.as_ref().unwrap();
        for name in [WORKSPACE_INIT_CONTAINER, WORKSPACE_EGRESS_CONTAINER] {
            let c = inits
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("{name} must exist"));
            let v = c
                .env
                .as_ref()
                .unwrap()
                .iter()
                .find(|e| e.name == scarab_workspace_client::STEP_TIMEOUT_ENV)
                .unwrap_or_else(|| panic!("{name} must carry the step timeout"));
            assert_eq!(
                v.value.as_deref(),
                Some("120"),
                "{name}: the SAME resolved number activeDeadlineSeconds gets"
            );
        }
    }

    /// With no helper resources configured, both wsfetch helpers get the
    /// defaults (git-bug e8b5967): a CPU request and no CPU limit, a memory
    /// request and a memory limit. The transfer budget env stays off — only
    /// a configured memory limit derives it, so the wsfetch binary's own
    /// default budget still applies. A partly configured knob keeps the
    /// configured axis requests==limits and defaults the other.
    #[test]
    fn unconfigured_helper_axes_get_the_defaults_and_no_budget() {
        let egress = egress_of(&drain_shape_pod());
        let res = egress.resources.as_ref().expect("defaults when unset");
        let requests = res.requests.as_ref().unwrap();
        let limits = res.limits.as_ref().unwrap();
        assert_eq!(requests.get("cpu"), Some(&Quantity("50m".into())));
        assert_eq!(requests.get("memory"), Some(&Quantity("64Mi".into())));
        assert_eq!(limits.get("memory"), Some(&Quantity("4096Mi".into())));
        assert_eq!(limits.get("cpu"), None, "a CPU limit throttles the drain");
        assert!(
            egress
                .env
                .as_ref()
                .unwrap()
                .iter()
                .all(|e| e.name != scarab_workspace_client::TRANSFER_BYTE_BUDGET_ENV),
            "a default memory limit derives no budget — the client default rules"
        );

        let partial = helper_resource_requirements(&scarab_pipeline::Resources {
            cpu_millis: None,
            memory_mib: Some(512),
        });
        let requests = partial.requests.as_ref().unwrap();
        let limits = partial.limits.as_ref().unwrap();
        assert_eq!(requests.get("memory"), Some(&Quantity("512Mi".into())));
        assert_eq!(limits.get("memory"), Some(&Quantity("512Mi".into())));
        assert_eq!(requests.get("cpu"), Some(&Quantity("50m".into())));
        assert_eq!(limits.get("cpu"), None);
    }

    /// Kills the token-volume coupling: a step with NO inputs used to get no
    /// token Secret at all, and the drain needs one for every workspace step.
    /// The egress mount must not depend on the fetcher existing.
    #[test]
    fn the_egress_helper_mounts_the_workspace_token_decoupled_from_inputs() {
        let pod = drain_shape_pod();
        let ps = pod.spec.as_ref().unwrap();
        // No inputs ⇒ no fetcher…
        assert!(
            !ps.init_containers
                .as_ref()
                .unwrap()
                .iter()
                .any(|c| c.name == WORKSPACE_INIT_CONTAINER),
            "no inputs must still mean no fetch container"
        );
        // …and STILL a token volume + egress mount.
        let egress = egress_of(&pod);
        let mount = egress
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == WORKSPACE_TOKEN_VOLUME)
            .expect("the drain authenticates to the Depot even with no inputs");
        assert_eq!(mount.read_only, Some(true));
        let volume = ps
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == WORKSPACE_TOKEN_VOLUME)
            .expect("token volume");
        assert_eq!(
            volume.secret.as_ref().unwrap().secret_name.as_deref(),
            Some("scarab-x-workspace")
        );
        // The untrusted step still never sees it.
        assert!(!ps.containers[0]
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .any(|m| m.name == WORKSPACE_TOKEN_VOLUME));
    }

    // ---- ADR-0061 s3-drain: record-first classification. -------------------

    fn success_record() -> scarab_workspace_client::DrainRecord {
        scarab_workspace_client::DrainRecord {
            root: "aa".repeat(32),
            pruned_root: None,
            identity: Some("bb".repeat(32)),
            files: 3,
            tree_bytes: 10,
            blobs_uploaded: 2,
            bytes_uploaded: 8,
            have_hits: 1,
            ingest_ms: 5,
            prune_ms: 0,
            cache_roots: Default::default(),
            error: None,
        }
    }

    /// The cause of a drain with no record keeps the helper's own reason
    /// (git-bug 068cc0b follow-up: an exit 12 said nothing about which 422).
    /// Stderr's last line wins, stdout is the fallback, and it is bounded.
    #[test]
    fn the_helper_last_line_is_kept_bounded_stderr_first() {
        let stderr = b"scarab-wsfetch: drain: drain state incomplete ... retrying in 500ms: x\n\
                       scarab-wsfetch: drain: record POST still incomplete after 10000ms \xe2\x80\x94 handing over: 422 drain_state_incomplete\n\n";
        assert_eq!(
            helper_last_line(stderr, b"ingest done\n").as_deref(),
            Some("scarab-wsfetch: drain: record POST still incomplete after 10000ms \u{2014} handing over: 422 drain_state_incomplete")
        );
        assert_eq!(
            helper_last_line(b"", b"only stdout\n").as_deref(),
            Some("only stdout")
        );
        assert_eq!(helper_last_line(b"\n  \n", b""), None);
        let long = "\u{e9}".repeat(HELPER_LINE_MAX + 50);
        let got = helper_last_line(long.as_bytes(), b"").unwrap();
        assert_eq!(
            got.chars().count(),
            HELPER_LINE_MAX + 1,
            "bounded, with an ellipsis"
        );
    }

    fn error_record(
        kind: scarab_workspace_client::DrainErrorKind,
        detail: &str,
    ) -> scarab_workspace_client::DrainRecord {
        scarab_workspace_client::DrainRecord {
            error: Some(scarab_workspace_client::DrainErrorRecord {
                kind,
                detail: detail.to_string(),
            }),
            ..success_record()
        }
    }

    /// Kills the exit-code-first mutation: a posted success record is the
    /// drain having HAPPENED, and no ugly-looking exec observation — a lost
    /// status frame, a nonzero code, even "executable not found" arriving
    /// late — may override it into a re-drive or a failure.
    #[test]
    fn a_success_record_publishes_whatever_the_exec_looked_like() {
        let rec = success_record();
        for exec in [
            DrainExecOutcome::Exit(0),
            DrainExecOutcome::Exit(12),
            DrainExecOutcome::StatusLost("no status frame".into()),
            DrainExecOutcome::Failure("executable file not found".into()),
            DrainExecOutcome::StartFailed("dial: broken pipe".into()),
        ] {
            assert_eq!(
                classify_drain(Some(&rec), &exec),
                DrainDecision::Publish,
                "record-first: {exec:?} must not override a success record"
            );
        }
    }

    /// Kills mapping the author's contract violation to a retry loop: an
    /// OutputContract record is permanent, and its verdict must carry the
    /// HELPER's detail (which names the missing path), not a CP paraphrase.
    #[test]
    fn an_output_contract_record_is_fatal_with_the_helpers_detail() {
        let rec = error_record(
            scarab_workspace_client::DrainErrorKind::OutputContract,
            "declared output `dist` matched nothing",
        );
        assert_eq!(
            classify_drain(Some(&rec), &DrainExecOutcome::Exit(11)),
            DrainDecision::OutputContract("declared output `dist` matched nothing".to_string())
        );
    }

    /// Kills escalating weather: a non-contract error record (an ingest that
    /// died mid-upload) is retryable — the next poll re-drains and the
    /// helper's `/have` dedup makes the retry cheap.
    #[test]
    fn a_non_contract_error_record_re_drives() {
        let rec = error_record(
            scarab_workspace_client::DrainErrorKind::Ingest,
            "put blob: connection reset",
        );
        assert!(matches!(
            classify_drain(Some(&rec), &DrainExecOutcome::Exit(10)),
            DrainDecision::Transient(_)
        ));
    }

    /// Kills the exit-11 hint falling into the transient catch-all: with no
    /// record, 11 is the helper's OutputContract verdict and re-driving it
    /// wedges an author error against the escalation clock.
    #[test]
    fn no_record_and_exit_11_is_an_output_contract_verdict() {
        assert!(matches!(
            classify_drain(None, &DrainExecOutcome::Exit(11)),
            DrainDecision::OutputContract(_)
        ));
    }

    /// Kills treating every unexplained exit as fatal: 10 (transient), 12
    /// (record POST failed after ingest) and a lost status frame are all "ask
    /// again next poll". Exit 0 is deliberately NOT in this list any more —
    /// see [`no_record_and_exit_0_is_fatal_config_naming_both_hypotheses`].
    #[test]
    fn indeterminate_outcomes_without_a_record_re_drive() {
        for exec in [
            DrainExecOutcome::Exit(10),
            DrainExecOutcome::Exit(12),
            DrainExecOutcome::Exit(1),
            DrainExecOutcome::StatusLost("torn down".into()),
            DrainExecOutcome::Failure("oom-killed".into()),
        ] {
            assert!(
                matches!(classify_drain(None, &exec), DrainDecision::Transient(_)),
                "{exec:?} must re-drive, bounded by the escalation clock"
            );
        }
    }

    /// Flipped from the Transient arm above (it used to claim 0-with-no-record
    /// was "the GET racing the POST" — impossible: the exec completes before
    /// the GET runs, and a current helper POSTs before exiting 0, exit 12 when
    /// the POST fails). An OLD wsfetch has no subcommands: the `drain` argv is
    /// ignored, it runs fetch and exits 0 with NO record, so classifying that
    /// as Transient re-runs the same stale binary to the 5-minute dead-letter.
    ///
    /// The class survived the e140121 audit (amendment 3 overruled the
    /// design's Transient flip: the flip's counterexamples cannot occur, and
    /// Transient would hand a REAL stale image 5-minute escalation laps).
    /// What the audit DID change is the cause: it must name BOTH hypotheses —
    /// the stale-binary signature AND a lost Postgres record row — because
    /// asserting only one misdirects the operator on the rare day it is the
    /// other.
    ///
    /// Mutations killed: reverting the `Exit(0)` arm to the transient
    /// catch-all (disguises image/control-plane skew as weather), and
    /// narrowing the cause back to a single hypothesis.
    #[test]
    fn no_record_and_exit_0_is_fatal_config_naming_both_hypotheses() {
        match classify_drain(None, &DrainExecOutcome::Exit(0)) {
            DrainDecision::FatalConfig(cause) => {
                assert!(
                    cause.contains("stale-binary signature") && cause.contains("drain subcommand"),
                    "the cause must name the stale helper image: {cause}"
                );
                assert!(
                    cause.contains("Postgres") && cause.contains("lost"),
                    "the cause must ALSO name the lost-record-row hypothesis: {cause}"
                );
            }
            other => panic!("0-with-no-record must be fatal config, got {other:?}"),
        }
    }

    /// Kills the old-image wedge: 126/127 (and the CRI's "executable file not
    /// found" spelling of the same fact) mean the egress image has no helper
    /// — image/control-plane skew. Transient here would grind an operator
    /// error against the step budget, the exact disguise 4cf03d7 forbids.
    #[test]
    fn a_missing_helper_binary_is_fatal_config_naming_skew() {
        for exec in [
            DrainExecOutcome::Exit(126),
            DrainExecOutcome::Exit(127),
            DrainExecOutcome::Failure(
                "OCI runtime exec failed: exec: \"scarab-wsfetch\": \
                 executable file not found in $PATH"
                    .into(),
            ),
        ] {
            match classify_drain(None, &exec) {
                DrainDecision::FatalConfig(cause) => assert!(
                    cause.contains("skew"),
                    "the cause must point the operator at the image: {cause}"
                ),
                other => panic!("{exec:?} must be fatal config, got {other:?}"),
            }
        }
    }

    /// Kills escalating a container that merely was not ready: an exec that
    /// never STARTED proves nothing about the image and must re-drive.
    #[test]
    fn an_exec_that_never_started_re_drives() {
        assert!(matches!(
            classify_drain(
                None,
                &DrainExecOutcome::StartFailed("container not running".into())
            ),
            DrainDecision::Transient(_)
        ));
    }

    /// The fence the record GET uses must be the VERBATIM env strings, not
    /// the sanitized labels — kills swapping `pod_fence` onto labels.
    #[test]
    fn pod_fence_reads_the_step_env_verbatim() {
        let step = step_with_attempt("Run With Spaces", "build", "a1");
        let fetch = sample_fetch();
        let pod = build_pod(
            &pod_name(&step),
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        assert_eq!(
            pod_fence(&pod),
            Some((
                "Run With Spaces".to_string(),
                "build".to_string(),
                "a1".to_string()
            )),
            "labels sanitize this run id; the fence must not"
        );
    }

    // Attack (git-bug 13f0c09): the step container's env names another
    // Attempt's fence, so the drain would read that Attempt's record. Safe
    // outcome: the fence is refused, because the Pod's name is not the name
    // of the fence its env claims.
    #[test]
    fn pod_fence_refuses_env_that_does_not_match_the_pods_name() {
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let built = |name: &str| {
            build_pod(
                name,
                "ns",
                &step,
                &busybox(),
                None,
                DEFAULT_STEP_TIMEOUT_SECS,
                true,
                Some(&fetch),
            )
        };
        // Built under its own name: the fence is read.
        assert!(pod_fence(&built(&pod_name(&step))).is_some());
        // A Pod named for another fence: refused.
        assert_eq!(pod_fence(&built("scarab-x")), None);
        let other = pod_name(&step_with_attempt("run-1", "build", "a2"));
        assert_eq!(pod_fence(&built(&other)), None);
        // The env rewritten to another Attempt's fence: refused.
        let mut pod = built(&pod_name(&step));
        let env = pod
            .spec
            .as_mut()
            .unwrap()
            .containers
            .iter_mut()
            .find(|c| c.name == STEP_CONTAINER)
            .unwrap()
            .env
            .as_mut()
            .unwrap();
        for e in env.iter_mut().filter(|e| e.name == "SCARAB_ATTEMPT") {
            e.value = Some("a2".into());
        }
        assert_eq!(pod_fence(&pod), None);
    }

    /// ADR-0061 s3-feed acceptance, at the grain `build_pod` owns: the feed
    /// container is the Scarab-owned fetcher, it is told the service URL and the
    /// roots **in merge order**, the token reaches it on tmpfs and NOWHERE else,
    /// and it runs non-root under the ADR-0039 baseline.
    #[test]
    fn the_feed_container_is_the_scarab_fetcher_with_a_tmpfs_token() {
        let step = step_with_attempt("run-1", "build", "a1");
        let mut spec = busybox();
        // Deliberately NOT sorted: a later input overlays an earlier one
        // (ADR-0007), so the env must preserve the authored order.
        spec.workspace_inputs = vec!["tree-b".into(), "tree-a".into()];
        let fetch = sample_fetch();
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let ps = pod.spec.as_ref().unwrap();
        let init = ps
            .init_containers
            .as_ref()
            .unwrap()
            .iter()
            .find(|c| c.name == WORKSPACE_INIT_CONTAINER)
            .expect("the fetcher init container");

        assert_eq!(
            init.image.as_deref(),
            Some("ghcr.io/acme/scarab-wsfetch:test"),
            "Scarab-owned image, never a busybox doorstop"
        );
        let env = init.env.as_ref().unwrap();
        let get = |k: &str| {
            env.iter()
                .find(|e| e.name == k)
                .and_then(|e| e.value.clone())
        };
        assert_eq!(
            get("SCARAB_WORKSPACE_URL").as_deref(),
            Some("http://scarab-workspace")
        );
        assert_eq!(
            get("SCARAB_SNAPSHOT_ROOTS").as_deref(),
            Some("tree-b,tree-a"),
            "merge order is the AUTHORED order — sorting here would change the result"
        );
        assert_eq!(
            get("SCARAB_WORKSPACE_TOKEN_FILE").as_deref(),
            Some("/scarab/secrets/workspace-token")
        );
        assert_eq!(
            get("SCARAB_WORKSPACE_TARGET").as_deref(),
            Some("/workspace")
        );

        // THE INVARIANT (ADR-0061 D1.4): the token itself is nowhere in the Pod
        // spec — not in the fetcher's env, not in the step's, not in an annotation.
        // Only a Secret *reference* is, and the Secret is tmpfs at mount time.
        let minted = workspace_token::mint(
            &fetch.token_secret,
            &workspace_token::step_claims(
                workspace_token::Fence {
                    run: "run-1".into(),
                    step: "build".into(),
                    attempt: "a1".into(),
                },
                0,
                spec.workspace_inputs.clone(),
            ),
        );
        let signature = minted.rsplit('.').next().unwrap().to_string();
        let rendered = serde_json::to_string(&pod).unwrap();
        assert!(
            !rendered.contains(&signature),
            "a workspace token must never appear in a PodSpec — it is readable by \
             anyone with `get pod`"
        );

        // tmpfs Secret volume, read-only, on the trusted helpers only (the
        // fetcher here; the egress helper's own mount is pinned by
        // `the_egress_helper_mounts_the_workspace_token_decoupled_from_inputs`).
        let mount = init
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == WORKSPACE_TOKEN_VOLUME)
            .expect("token mount");
        assert_eq!(mount.mount_path, "/scarab/secrets");
        assert_eq!(mount.read_only, Some(true));
        let volume = ps
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == WORKSPACE_TOKEN_VOLUME)
            .expect("token volume");
        assert_eq!(
            volume.secret.as_ref().unwrap().secret_name.as_deref(),
            Some("scarab-x-workspace")
        );
        assert!(
            !ps.containers[0]
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .any(|m| m.name == WORKSPACE_TOKEN_VOLUME),
            "the untrusted step container must not be able to read the token"
        );

        // ADR-0039: the helper is non-root at uid 65532 with every capability
        // dropped. `busybox:latest` is refused by this baseline, which is exactly
        // why the doorstop had to be pinned — a Scarab-owned image just complies.
        let sc = init.security_context.as_ref().expect("baseline");
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.run_as_user, Some(65532));
        assert_eq!(sc.privileged, Some(false));
        assert_eq!(sc.allow_privilege_escalation, Some(false));
        assert_eq!(
            sc.capabilities.as_ref().unwrap().drop,
            Some(vec!["ALL".to_string()])
        );
        assert_eq!(sc.seccomp_profile.as_ref().unwrap().type_, "RuntimeDefault");
    }

    /// Guard #1 of ADR-0061 D2.3, control-plane half: every eagerly-provisioned
    /// Pod bumps a counter, so "are we still standing on the stepping stone?" is
    /// an observable number rather than a code read.
    #[test]
    fn every_eager_feed_is_counted() {
        let step = step_with_attempt("run-1", "build", "a1");
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-a".into()];
        let fetch = sample_fetch();
        let before = eager_fetch_total();
        for _ in 0..2 {
            build_pod(
                "scarab-x",
                "ns",
                &step,
                &spec,
                None,
                DEFAULT_STEP_TIMEOUT_SECS,
                true,
                Some(&fetch),
            );
        }
        assert_eq!(eager_fetch_total(), before + 2);
        // A Pod with nothing to fetch is not an eager fetch.
        let at = eager_fetch_total();
        build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        assert_eq!(eager_fetch_total(), at);
    }

    /// Fail-closed, and the reason it must be: a Step whose `/workspace` is
    /// silently empty does not fail — it produces a WRONG ANSWER, and then claims
    /// in the durable record to have tested a tree that was never there. There is
    /// deliberately no fallback to the deleted control-plane feed (ADR-0061 D2.3).
    #[test]
    fn a_step_with_inputs_and_no_workspace_service_cannot_be_launched() {
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-a".into()];
        let err = workspace_feed_is_satisfiable(&spec, true, None).unwrap_err();
        assert!(err.contains("no workspace service is configured"), "{err}");

        // A service configured ⇒ fine.
        let fetch = sample_fetch();
        assert!(workspace_feed_is_satisfiable(&spec, true, Some(&fetch)).is_ok());
        // No inputs used to mean "no service needed". ADR-0061 s3-drain widened
        // the gate: the egress helper drains EVERY workspace step to the Depot
        // with the workspace token, so a workspace step without a service would
        // mount a token Secret nothing ever creates and could never publish.
        assert!(
            workspace_feed_is_satisfiable(&busybox(), true, None).is_err(),
            "a workspace step with no inputs still drains; refusing at launch \
             beats a Pod wedged on FailedMount"
        );
        assert!(workspace_feed_is_satisfiable(&busybox(), true, Some(&fetch)).is_ok());
        // Workspace flow off entirely (tests / object-store-less dev) ⇒ untouched.
        assert!(workspace_feed_is_satisfiable(&spec, false, None).is_ok());
    }

    /// The fetcher can FAIL where the doorstop it replaced structurally could not,
    /// so a Pod whose workspace was never provisioned must get a verdict instead
    /// of sitting `Pending` until the step timeout. Transient fetch failures are
    /// `Infra { never_started: true }` — the step's process never ran, so no
    /// side effect is possible — while exit 2 is `MissingInputs` since ticket
    /// e140121 (the full table lives in
    /// [`fetch_exit_codes_map_to_the_e140121_table`]; this test pins the two
    /// PHASES — Failed and still-Pending — sharing the classification).
    #[test]
    fn a_failed_workspace_fetch_is_never_started_infra_not_a_hang() {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateTerminated, ContainerStateWaiting, ContainerStatus,
            PodStatus,
        };
        let fetch_exited = |code: i32| ContainerStatus {
            name: WORKSPACE_INIT_CONTAINER.into(),
            state: Some(ContainerState {
                terminated: Some(ContainerStateTerminated {
                    exit_code: code,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        // The step container exists but never ran — it is `waiting: PodInitializing`.
        let step_waiting = ContainerStatus {
            name: STEP_CONTAINER.into(),
            state: Some(ContainerState {
                waiting: Some(ContainerStateWaiting {
                    reason: Some("PodInitializing".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let pod = |phase: &str, code: i32| Pod {
            status: Some(PodStatus {
                phase: Some(phase.into()),
                container_statuses: Some(vec![step_waiting.clone()]),
                init_container_statuses: Some(vec![fetch_exited(code)]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let never_started = |fetch_exit: i32| ExecState::Failed {
            exit_code: None,
            class: FailureClass::Infra {
                never_started: true,
            },
            // The cause names the failed fetch and its exit (4cf03d7).
            cause: Some(format!(
                "workspace fetch init container failed (exit {fetch_exit}) — \
                 the step's inputs were never provisioned (ADR-0061 s3-feed)"
            )),
        };
        // Transient (1) is never-started infra: bounded auto-retry, and a
        // short Depot outage is absorbed INSIDE attempt 1's in-Pod window.
        assert_eq!(pod_state(&pod("Failed", 1)), never_started(1));
        // And before the phase flips: an init container that exited non-zero under
        // `restartPolicy: Never` is never retried, so there is nothing to wait for.
        assert_eq!(pod_state(&pod("Pending", 1)), never_started(1));
        // A fetcher that SUCCEEDED is not a failure signal.
        assert_eq!(pod_state(&pod("Pending", 0)), ExecState::Pending);
        // Exit 2 stopped being infra (ticket e140121): NotFound-only means the
        // snapshot is gone from every tier — MissingInputs, one attempt, and
        // the cause names the recovery that exists (Rerun/Retry widening).
        match pod_state(&pod("Failed", 2)) {
            ExecState::Failed {
                class: FailureClass::MissingInputs,
                cause: Some(cause),
                ..
            } => assert!(
                cause.contains("Rerun/Retry") && cause.contains("evicted"),
                "the cause must name the recovery: {cause}"
            ),
            other => panic!("fetch exit 2 must classify MissingInputs, got {other:?}"),
        }
    }

    /// The e140121 exit-code table at the fn grain, both phases sharing it via
    /// `classify_fetch_exit`. Mutations killed: 2→Infra burns 3 pods on
    /// evicted content then dead-letters a run the operator cannot fix;
    /// 4→Infra grinds a broken deployment against the auto-retry budget;
    /// 3→Config makes an EXPIRED token permanent when the next attempt's
    /// fresh mint would have healed it; and any unlisted code (137!) leaving
    /// `Infra{never_started: true}` is pinned because this classification
    /// PREEMPTS `classify_failed_pod` — narrowing the default arm would
    /// silently reclassify kills of the fetcher.
    #[test]
    fn fetch_exit_codes_map_to_the_e140121_table() {
        use scarab_workspace_client as wc;
        let infra = FailureClass::Infra {
            never_started: true,
        };
        // 1: transient after the in-Pod window.
        assert_eq!(classify_fetch_exit(wc::EXIT_FETCH_TRANSIENT, None).0, infra);
        // 2: gone from every tier.
        let (class, cause) = classify_fetch_exit(wc::EXIT_FETCH_MISSING_INPUTS, None);
        assert_eq!(class, FailureClass::MissingInputs);
        assert!(cause.contains("Rerun/Retry"), "{cause}");
        // 3: denied — infra (a fresh attempt mints a fresh token), cause
        // names the token's exp story so persistent skew is diagnosable.
        let (class, cause) = classify_fetch_exit(wc::EXIT_FETCH_DENIED, None);
        assert_eq!(class, infra);
        assert!(
            cause.contains("token") && cause.contains("24h"),
            "the auth cause must name the credential and its exp: {cause}"
        );
        // 4: env/skew permanents — Config, fail fast.
        let (class, cause) = classify_fetch_exit(wc::EXIT_FETCH_CONFIG, None);
        assert_eq!(class, FailureClass::Config);
        assert!(cause.contains("skew"), "{cause}");
        // 5 (ticket 2e1a458): a fan-in type conflict — Config, fail fast,
        // and the cause carries the fetcher's own termination message (path
        // + both roots) when it is there.
        let (class, cause) = classify_fetch_exit(
            wc::EXIT_FETCH_INPUT_CONFLICT,
            Some("workspace input conflict: type conflict at \"dist\": root[0] … root[1] …"),
        );
        assert_eq!(class, FailureClass::Config);
        assert!(
            cause.contains("dist") && cause.contains("root[0]") && cause.contains("root[1]"),
            "the exit-5 cause must carry the message naming path + both roots: {cause}"
        );
        let (class, cause) = classify_fetch_exit(wc::EXIT_FETCH_INPUT_CONFLICT, None);
        assert_eq!(
            class,
            FailureClass::Config,
            "exit 5 is Config even without a message"
        );
        assert!(cause.contains("inputs:"), "{cause}");
        // PINNED default: 137 (OOM/SIGKILL of the fetcher) and unknown codes
        // stay never-started infra.
        for code in [137, 42, 255] {
            assert_eq!(classify_fetch_exit(code, None).0, infra, "exit {code}");
        }
    }

    /// The narrowness of `workspace_fetch_failed` is load-bearing: the egress
    /// barrier and the results sidecar are ALSO `init_container_statuses` entries,
    /// they are terminated by the kubelet when the Pod ends, and they routinely
    /// exit non-zero (137) for a step that ran and produced a real verdict.
    /// Reading them as provisioning failures would report `never_started: true`
    /// for a step that had side effects — the one thing that classification exists
    /// to get right (ADR-0047).
    #[test]
    fn a_dying_sidecar_is_not_a_failed_workspace_fetch() {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateTerminated, ContainerStatus, PodStatus,
        };
        let killed = |name: &str| ContainerStatus {
            name: name.into(),
            state: Some(ContainerState {
                terminated: Some(ContainerStateTerminated {
                    exit_code: 137,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let pod = Pod {
            status: Some(PodStatus {
                phase: Some("Failed".into()),
                container_statuses: Some(vec![ContainerStatus {
                    name: STEP_CONTAINER.into(),
                    state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            exit_code: 1,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                init_container_statuses: Some(vec![
                    killed(WORKSPACE_EGRESS_CONTAINER),
                    killed("scarab-results-egress"),
                    killed("service-0"),
                    // The fetcher itself SUCCEEDED.
                    ContainerStatus {
                        name: WORKSPACE_INIT_CONTAINER.into(),
                        state: Some(ContainerState {
                            terminated: Some(ContainerStateTerminated {
                                exit_code: 0,
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(workspace_fetch_failed(&pod).is_none());
        assert_eq!(
            pod_state(&pod),
            ExecState::Failed {
                exit_code: Some(1),
                class: FailureClass::Step,
                cause: None,
            },
            "the step's own verdict, not a sidecar's exit code"
        );
    }

    // git-bug b04697f (dogfood): "clone, then build IN the workspace" — the single
    // most common CI shape — must be able to WRITE the CAS-restored `/workspace`.
    //
    // The workspace arrives owned by uid/gid 65532 — the FETCHER's uid now
    // (ADR-0061 s3-feed), the control plane's before that — and is made
    // group-writable at feed time, while the ADR-0039 baseline drops ALL
    // capabilities — `DAC_OVERRIDE` included — so *group membership* is the whole
    // mechanism, even for an admitted `run_as_root` step at uid 0. Assert that
    // membership is granted explicitly on every workspace Pod, and that a
    // uid-pinning sidecar service (ADR-0058) never displaces the workspace
    // `fsGroup` (git-bug 908f534).
    //
    // The widening itself (`chmod -R g+rwX` + setgid dirs) moved INTO the fetcher
    // and is tested there:
    // `crates/scarab-workspace-client/src/bin/scarab-wsfetch.rs::widening_grants_the_group_exactly_what_a_step_needs`.
    #[test]
    fn workspace_steps_are_always_members_of_the_workspace_group() {
        use scarab_pipeline::ServiceSpec;
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let workspace_pod = |spec: &StepSpec| {
            build_pod(
                "scarab-x",
                "ns",
                &step,
                spec,
                None,
                DEFAULT_STEP_TIMEOUT_SECS,
                true,
                Some(&fetch),
            )
        };

        // A stock root image (e.g. `rust:1-bookworm`) forces `run_as_root`, and the
        // step builds into the restored workspace.
        let mut spec = busybox();
        spec.run_as_root = true;
        spec.workspace_inputs = vec!["tree-from-clone".into()];
        let ps = workspace_pod(&spec).spec.unwrap();
        let psc = ps.security_context.as_ref().expect("pod security context");
        assert_eq!(psc.fs_group, Some(65532));
        assert_eq!(
            psc.supplemental_groups,
            Some(vec![65532]),
            "a run_as_root step must be in the workspace-owning group — it has no \
             DAC_OVERRIDE to fall back on"
        );
        // ...and it is still the restricted sandbox: no capability was handed back.
        let sc = ps.containers[0].security_context.as_ref().unwrap();
        assert_eq!(
            sc.capabilities.as_ref().unwrap().drop,
            Some(vec!["ALL".to_string()])
        );
        assert!(sc.capabilities.as_ref().unwrap().add.is_none());
        assert_eq!(sc.privileged, Some(false));
        assert_eq!(sc.allow_privilege_escalation, Some(false));

        // A sidecar service that pins its own non-root uid must NOT take the
        // Pod-level fsGroup (git-bug 908f534): the kubelet would chown
        // `/workspace` to the service's gid and refuse the step its own
        // workspace. Ownership stays with the workspace group; the service's
        // gid rides supplementalGroups.
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-from-clone".into()];
        spec.services = vec![ServiceSpec {
            image: "postgres:16".into(),
            ports: vec![5432],
            run_as_user: Some(999),
            ..Default::default()
        }];
        let psc = workspace_pod(&spec)
            .spec
            .unwrap()
            .security_context
            .expect("pod security context");
        assert_eq!(
            psc.fs_group,
            Some(65532),
            "/workspace ownership is the step's contract — a service never wins fsGroup"
        );
        assert!(
            psc.supplemental_groups
                .as_ref()
                .is_some_and(|g| g.contains(&65532) && g.contains(&999)),
            "the step keeps its workspace group AND the service keeps its gid: {:?}",
            psc.supplemental_groups
        );

        // No workspace => no workspace group (unchanged shape).
        let ps = build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        )
        .spec
        .unwrap();
        assert!(ps.security_context.is_none());
    }

    // git-bug 908f534 — the exact broken combo: a step with `needs:` (workspace
    // inputs, so the FETCHER must materialize `/workspace`) AND a sidecar service
    // pinning a non-root uid. The old shape let the service's gid displace the
    // Pod fsGroup: the kubelet chowned the `/workspace` emptyDir to the service's
    // group and the fetcher (uid 65532) was refused the very workspace it exists
    // to provision — "reports success but structurally cannot work". Assert the
    // whole delivery chain: workspace ownership stays 65532, the service's gid is
    // membership-only, and the fetcher's effective groups include 65532.
    #[test]
    fn needs_plus_uid_pinning_service_keeps_workspace_fs_group() {
        use scarab_pipeline::ServiceSpec;
        let step = step_with_attempt("run-1", "build", "a1");
        let fetch = sample_fetch();
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-from-upstream".into()]; // `needs:`
        spec.services = vec![ServiceSpec {
            image: "postgres:16".into(),
            ports: vec![5432],
            run_as_user: Some(999),
            ..Default::default()
        }];
        let ps = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        )
        .spec
        .unwrap();

        let psc = ps.security_context.as_ref().expect("pod security context");
        // Ownership: the kubelet chowns `/workspace` to the workspace group…
        assert_eq!(
            psc.fs_group,
            Some(65532),
            "fsGroup must be WORKSPACE_GID even with a uid-pinning service"
        );
        // …the service gets membership, never ownership…
        assert!(
            psc.supplemental_groups
                .as_ref()
                .is_some_and(|g| g.contains(&999)),
            "the service's pinned gid rides supplementalGroups: {:?}",
            psc.supplemental_groups
        );
        // …and the fetcher's effective groups include 65532: uid 65532 plus the
        // Pod-level supplementalGroups (fsGroup is also folded into every
        // container's supplementary groups by the kubelet). Its container context
        // must not pin a conflicting group.
        let inits = ps.init_containers.as_ref().unwrap();
        let fetcher = inits
            .iter()
            .find(|c| c.name == WORKSPACE_INIT_CONTAINER)
            .expect("the fetcher init container (needs: means inputs to restore)");
        let fsc = fetcher.security_context.as_ref().unwrap();
        assert_eq!(fsc.run_as_user, Some(65532));
        assert_eq!(
            fsc.run_as_group, None,
            "primary gid comes from the image (65532)"
        );
        assert!(
            psc.supplemental_groups
                .as_ref()
                .is_some_and(|g| g.contains(&65532)),
            "supplementalGroups must carry the workspace gid for every container"
        );
    }

    /// ADR-0076 §9: a Step with a forge credential runs its own image and
    /// command, and gets the token and username as files on a read-only
    /// tmpfs Secret volume on its own container — never as env.
    #[test]
    fn build_pod_mounts_a_forge_token_as_files_never_env() {
        use scarab_engine::{ForgeCredential, ForgeTokenConfig};
        let step = step_with_attempt("run-1", "checkout/git", "a1");
        let mut spec = busybox();
        spec.image = "ghcr.io/acme/scarab-clone@sha256:abc".into();
        spec.forge_token = Some(ForgeTokenConfig {
            access: scarab_pipeline::ForgeToken::Read,
            owner: "acme".into(),
            name: "web".into(),
            read_only: false,
            trusted_library: None,
            credential: Some(ForgeCredential {
                username: "x-access-token".into(),
                token: "sekret-token".into(),
                minted: true,
            }),
        });
        let fetch = sample_fetch();
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let ps = pod.spec.as_ref().unwrap();
        let c = &ps.containers[0];
        assert_eq!(
            c.image.as_deref(),
            Some("ghcr.io/acme/scarab-clone@sha256:abc")
        );
        let env = c.env.as_ref().unwrap();
        assert!(
            env.iter()
                .all(|e| e.value.as_deref() != Some("sekret-token") && !e.name.contains("TOKEN")),
            "no env var carries or names the forge token: {env:?}"
        );
        let m = c
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == FORGE_SECRETS_VOLUME)
            .unwrap();
        assert_eq!(m.mount_path, "/scarab/secrets");
        assert_eq!(m.read_only, Some(true));
        let v = ps
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == FORGE_SECRETS_VOLUME)
            .unwrap();
        assert_eq!(
            v.secret.as_ref().unwrap().secret_name.as_deref(),
            Some("scarab-x-v-token")
        );
        // Only the Step container mounts it: no helper container does.
        for helper in ps.init_containers.iter().flatten() {
            assert!(helper
                .volume_mounts
                .iter()
                .flatten()
                .all(|m| m.name != FORGE_SECRETS_VOLUME));
        }
        // The token is in no part of the Pod spec.
        assert!(!serde_json::to_string(&pod)
            .unwrap()
            .contains("sekret-token"));

        // No credential minted: no volume.
        spec.forge_token.as_mut().unwrap().credential = None;
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        assert!(pod
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .iter()
            .flatten()
            .all(|v| v.name != FORGE_SECRETS_VOLUME));
    }

    /// ADR-0014 (git-bug bcf2c11): a Step's own secrets reach it as files
    /// at `/scarab/secrets/<name>` from a per-Pod Secret, and as env only
    /// for an `env: true` secret, through `secretKeyRef`. No resolved value
    /// is anywhere in the Pod spec.
    #[test]
    fn build_pod_mounts_step_secrets_as_files_and_never_puts_a_value_in_the_spec() {
        let step = step_with_attempt("run-1", "deploy", "a1");
        let mut spec = busybox();
        spec.secrets = vec![
            "DB_PASSWORD".into(),
            scarab_pipeline::SecretRef::file_and_env("ARGOCD_AUTH_TOKEN"),
        ];
        spec.resolved_secrets = scarab_engine::ResolvedSecrets(vec![
            ("DB_PASSWORD".into(), "sekret-db-pw".into()),
            ("ARGOCD_AUTH_TOKEN".into(), "sekret-argo".into()),
        ]);
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let json = serde_json::to_string(&pod).unwrap();
        for value in ["sekret-db-pw", "sekret-argo"] {
            assert!(!json.contains(value), "{value} is in the Pod spec: {json}");
        }
        let ps = pod.spec.as_ref().unwrap();
        let c = &ps.containers[0];
        let m = c
            .volume_mounts
            .iter()
            .flatten()
            .find(|m| m.name == STEP_SECRETS_VOLUME)
            .expect("secrets volume mounted");
        assert_eq!(m.mount_path, "/scarab/secrets");
        assert_eq!(m.read_only, Some(true));
        let v = ps
            .volumes
            .iter()
            .flatten()
            .find(|v| v.name == STEP_SECRETS_VOLUME)
            .unwrap();
        let sources = v.projected.as_ref().unwrap().sources.as_ref().unwrap();
        let names: Vec<&str> = sources
            .iter()
            .map(|p| p.secret.as_ref().unwrap().name.as_str())
            .collect();
        assert_eq!(
            names,
            ["scarab-x-v-secrets"],
            "no forge credential: one source"
        );

        let env = c.env.as_ref().unwrap();
        assert!(
            env.iter().all(|e| e.name != "DB_PASSWORD"),
            "file only: {env:?}"
        );
        let argo = env.iter().find(|e| e.name == "ARGOCD_AUTH_TOKEN").unwrap();
        assert_eq!(argo.value, None);
        let r = argo
            .value_from
            .as_ref()
            .unwrap()
            .secret_key_ref
            .as_ref()
            .unwrap();
        assert_eq!(
            (r.name.as_str(), r.key.as_str()),
            ("scarab-x-v-secrets", "ARGOCD_AUTH_TOKEN")
        );
        assert!(env
            .iter()
            .any(|e| e.name == "SCARAB_SECRETS" && e.value.as_deref() == Some("/scarab/secrets")));

        // The Secret the volume and the reference name holds every value.
        let secret = step_secrets_secret("scarab-x", "ns", &Pod::default(), &spec).unwrap();
        assert_eq!(secret.metadata.name.as_deref(), Some("scarab-x-v-secrets"));
        assert!(secret.string_data.is_none(), "values are bytes, in `data`");
        let data = secret.data.unwrap();
        assert_eq!(data["DB_PASSWORD"].0, b"sekret-db-pw");
        assert_eq!(data["ARGOCD_AUTH_TOKEN"].0, b"sekret-argo");

        // Nothing resolved (no deploy context, a locked-out Run): no Secret,
        // so no volume or reference to one that would never exist.
        spec.resolved_secrets = Default::default();
        assert!(step_secrets_secret("scarab-x", "ns", &Pod::default(), &spec).is_none());
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let ps = pod.spec.as_ref().unwrap();
        assert!(ps
            .volumes
            .iter()
            .flatten()
            .all(|v| v.name != STEP_SECRETS_VOLUME));
        assert!(ps.containers[0]
            .env
            .iter()
            .flatten()
            .all(|e| e.value_from.is_none()));
    }

    /// A Step with a forge credential and its own secrets gets both in
    /// `/scarab/secrets`: one projected volume over the two Secrets.
    #[test]
    fn step_secrets_and_a_forge_credential_share_the_secrets_directory() {
        use scarab_engine::{ForgeCredential, ForgeTokenConfig};
        let step = step_with_attempt("run-1", "push", "a1");
        let mut spec = busybox();
        spec.forge_token = Some(ForgeTokenConfig {
            access: scarab_pipeline::ForgeToken::Write,
            owner: "acme".into(),
            name: "web".into(),
            read_only: false,
            trusted_library: None,
            credential: Some(ForgeCredential {
                username: "x-access-token".into(),
                token: "sekret-token".into(),
                minted: true,
            }),
        });
        spec.secrets = vec!["NPM_TOKEN".into()];
        spec.resolved_secrets =
            scarab_engine::ResolvedSecrets(vec![("NPM_TOKEN".into(), "sekret-npm".into())]);
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let json = serde_json::to_string(&pod).unwrap();
        assert!(!json.contains("sekret-token") && !json.contains("sekret-npm"));
        let ps = pod.spec.as_ref().unwrap();
        let mounts: Vec<&str> = ps.containers[0]
            .volume_mounts
            .iter()
            .flatten()
            .filter(|m| m.mount_path == "/scarab/secrets")
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(mounts, [STEP_SECRETS_VOLUME], "one mount at the path");
        let v = ps
            .volumes
            .iter()
            .flatten()
            .find(|v| v.name == STEP_SECRETS_VOLUME)
            .unwrap();
        let names: Vec<&str> = v
            .projected
            .as_ref()
            .unwrap()
            .sources
            .iter()
            .flatten()
            .map(|p| p.secret.as_ref().unwrap().name.as_str())
            .collect();
        assert_eq!(names, ["scarab-x-v-secrets", "scarab-x-v-token"]);
    }

    /// The forge-token Secret carries the token and the username as mounted
    /// files, and the repository and whether it was minted as annotations
    /// the Step does not see.
    #[test]
    fn the_forge_token_secret_holds_the_credential() {
        use scarab_engine::{ForgeCredential, ForgeTokenConfig};
        let mut spec = busybox();
        spec.forge_token = Some(ForgeTokenConfig {
            access: scarab_pipeline::ForgeToken::Read,
            owner: "acme".into(),
            name: "web".into(),
            read_only: false,
            trusted_library: None,
            credential: Some(ForgeCredential {
                username: "x-access-token".into(),
                token: "ghs_minted".into(),
                minted: true,
            }),
        });
        let secret = forge_token_secret("scarab-x", "ns", &Pod::default(), &spec).unwrap();
        assert_eq!(secret.metadata.name.as_deref(), Some("scarab-x-v-token"));
        let data = secret.string_data.unwrap();
        assert_eq!(data[FORGE_TOKEN_KEY], "ghs_minted");
        assert_eq!(
            secret.metadata.annotations.unwrap()[ANNOTATION_FORGE_MINTED],
            "true"
        );
        // No credential on the launch: no Secret.
        spec.forge_token.as_mut().unwrap().credential = None;
        assert!(forge_token_secret("scarab-x", "ns", &Pod::default(), &spec).is_none());
    }

    /// A step spec that carries every credential a launch can mount, and a
    /// sidecar service.
    fn credentialed_spec() -> StepSpec {
        use scarab_engine::{ForgeCredential, ForgeTokenConfig, RegistryAuthConfig};
        let mut spec = busybox();
        spec.forge_token = Some(ForgeTokenConfig {
            access: scarab_pipeline::ForgeToken::Read,
            owner: "acme".into(),
            name: "web".into(),
            read_only: false,
            trusted_library: None,
            credential: Some(ForgeCredential {
                username: "x-access-token".into(),
                token: "ghs_minted".into(),
                minted: true,
            }),
        });
        spec.secrets = vec![
            "NPM_TOKEN".into(),
            scarab_pipeline::SecretRef {
                name: "DB_PASS".into(),
                env: true,
            },
        ];
        spec.resolved_secrets = scarab_engine::ResolvedSecrets(vec![
            ("NPM_TOKEN".into(), "sekret-npm".into()),
            ("DB_PASS".into(), "sekret-db".into()),
        ]);
        spec.registry_auth = Some(RegistryAuthConfig {
            registry_auth_json: Some(
                r#"{"auths":{"registry.corp":{"auth":"Y2k6czNjcmV0"}}}"#.into(),
            ),
            ..Default::default()
        });
        spec.oidc_token = Some("eyJ.oidc.sig".into());
        spec.services = vec![scarab_pipeline::ServiceSpec {
            image: "postgres:16".into(),
            ..Default::default()
        }];
        spec
    }

    /// Every value of every Secret `pod`'s `step` and `service-N` containers
    /// can read (mounted volumes and `secretKeyRef`s), from the Secrets the
    /// launch writes, and the names of every Secret they read.
    fn readable_secret_values(
        pod: &Pod,
        written: &[k8s_openapi::api::core::v1::Secret],
    ) -> (Vec<Vec<u8>>, Vec<String>) {
        let spec = pod.spec.as_ref().unwrap();
        let volume_secrets = |volume: &str| -> Vec<String> {
            let Some(v) = spec.volumes.iter().flatten().find(|v| v.name == volume) else {
                return Vec::new();
            };
            let mut names: Vec<String> = v
                .secret
                .as_ref()
                .and_then(|s| s.secret_name.clone())
                .into_iter()
                .collect();
            for src in v
                .projected
                .as_ref()
                .and_then(|p| p.sources.as_ref())
                .into_iter()
                .flatten()
            {
                if let Some(s) = &src.secret {
                    names.push(s.name.clone());
                }
            }
            names
        };
        let mut names = Vec::new();
        let readers = spec
            .containers
            .iter()
            .chain(spec.init_containers.iter().flatten())
            .filter(|c| c.name == STEP_CONTAINER || c.name.starts_with("service-"));
        for c in readers {
            for m in c.volume_mounts.iter().flatten() {
                names.extend(volume_secrets(&m.name));
            }
            for e in c.env.iter().flatten() {
                if let Some(r) = e
                    .value_from
                    .as_ref()
                    .and_then(|v| v.secret_key_ref.as_ref())
                {
                    names.push(r.name.clone());
                }
            }
            for f in c.env_from.iter().flatten() {
                if let Some(r) = &f.secret_ref {
                    names.push(r.name.clone());
                }
            }
        }
        names.sort();
        names.dedup();
        let mut values = Vec::new();
        for name in &names {
            let secret = written
                .iter()
                .find(|s| s.metadata.name.as_deref() == Some(name.as_str()))
                .unwrap_or_else(|| panic!("the launch writes no Secret named {name}"));
            values.extend(secret.data.iter().flatten().map(|(_, v)| v.0.clone()));
            values.extend(
                secret
                    .string_data
                    .iter()
                    .flatten()
                    .map(|(_, v)| v.clone().into_bytes()),
            );
        }
        (values, names)
    }

    /// I1a (85b29e0 J-1, no cluster): every value of every Secret a labelled
    /// Pod's `step` and `service-N` containers can read is in
    /// `mounted_secret_values()`, the set the value ledger records before
    /// the Secrets are written; the workspace and results tokens are read by
    /// neither. Checked on the Pod after placement is applied, as launched.
    /// Kills: a value kind missing from `mounted_secret_values`; an uncovered
    /// Secret key or `secretKeyRef`.
    #[test]
    fn every_mounted_value_is_in_mounted_secret_values() {
        let spec = credentialed_spec();
        let step = step_with_attempt("run-1", "deploy", "a1");
        let fetch = WorkspaceFetch {
            url: "http://depot".into(),
            token_secret: b"k".to_vec(),
            fetcher_image: "wsfetch".into(),
            helper_resources: Default::default(),
            cache_home: Default::default(),
        };
        let built = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            Some(&ResultsEgress {
                sidecar_image: "egress".into(),
                base_url: "http://results".into(),
                token_secret: b"r".to_vec(),
            }),
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let pod = apply_placement(built, "deploy", &spec, &PlacementConfig::default()).unwrap();
        assert!(has_value_ledger_label(&pod));
        let p = Pod::default();
        let written: Vec<_> = [
            step_secrets_secret("scarab-x", "ns", &p, &spec),
            registry_secret("scarab-x", "ns", &p, &spec),
            forge_token_secret("scarab-x", "ns", &p, &spec),
            oidc_secret("scarab-x", "ns", &p, &spec),
        ]
        .into_iter()
        .flatten()
        .collect();
        let (values, names) = readable_secret_values(&pod, &written);
        assert!(!values.is_empty());
        let ledger: Vec<Vec<u8>> = spec
            .mounted_secret_values()
            .into_iter()
            .map(|v| v.value)
            .collect();
        for v in &values {
            if v == b"x-access-token" {
                continue; // the forge username is not a credential
            }
            assert!(
                ledger.contains(v),
                "{} is readable but not in the ledger",
                String::from_utf8_lossy(v)
            );
        }
        assert!(
            !names
                .iter()
                .any(|n| n == &workspace_secret_name("scarab-x")),
            "the step must not read the workspace token: {names:?}"
        );
    }

    /// I1a: a Pod this version builds carries the value-ledger label and
    /// mounts none of the Secret names an earlier version wrote (those can
    /// be rewritten by a 0.6.x process); a shared-service Pod is labelled
    /// too. Kills: an old-named mount; a missing label.
    #[test]
    fn a_labelled_pod_mounts_only_v_named_secrets() {
        let spec = credentialed_spec();
        let built = build_pod(
            "scarab-x",
            "ns",
            &step_with_attempt("run-1", "deploy", "a1"),
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let pod = apply_placement(built, "deploy", &spec, &PlacementConfig::default()).unwrap();
        assert!(has_value_ledger_label(&pod));
        let referenced = pod_secret_names(&pod);
        assert!(
            referenced.iter().any(|n| n.contains("-v-")),
            "{referenced:?}"
        );
        for legacy in ["secrets", "registry", "token", "oidc"] {
            let old = format!("scarab-x-{legacy}");
            assert!(
                !referenced.contains(&old),
                "{old} is mounted: {referenced:?}"
            );
        }
        let service = build_service_pod("run-1", "db", 1, "ns", &Default::default());
        assert!(has_value_ledger_label(&service));
        // Deleting a unit's Secrets covers both naming schemes.
        let names = unit_secret_names("scarab-x");
        assert!(names.contains(&"scarab-x-v-token".to_string()));
        assert!(names.contains(&format!("scarab-x-{}", "token")));
    }

    /// The `-v-` Secrets the launch writes for `spec` on Pod `scarab-x`.
    fn written_v_secrets(spec: &StepSpec) -> Vec<k8s_openapi::api::core::v1::Secret> {
        let p = Pod::default();
        [
            step_secrets_secret("scarab-x", "ns", &p, spec),
            registry_secret("scarab-x", "ns", &p, spec),
            forge_token_secret("scarab-x", "ns", &p, spec),
            oidc_secret("scarab-x", "ns", &p, spec),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// RT-M3 (85b29e0): a step whose registry credential Scarab derives
    /// from the forge (a token that can write packages) mounts a
    /// dockerconfigjson the executor builds; the value ledger builds its
    /// own copy of that JSON. Every value of every `-v-` Secret the launch
    /// writes is in `mounted_secret_values()`. Kills: the derived branch of
    /// `mounted_secret_values` removed; the ledger's JSON drifting from
    /// `registry_dockerconfig`'s.
    #[test]
    fn a_forge_derived_registry_credential_is_in_mounted_secret_values() {
        let mut spec = credentialed_spec();
        spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
            owner: "acme".into(),
            name: "web".into(),
            derived_auth: Some(scarab_engine::RegistryCredential {
                registry: "ghcr.io".into(),
                username: "x-access-token".into(),
                token: "ghs_registry_write".into(),
            }),
            ..Default::default()
        });
        let written = written_v_secrets(&spec);
        assert!(
            written
                .iter()
                .any(|s| s.metadata.name.as_deref() == Some(&registry_secret_name("scarab-x"))),
            "the derived credential's Secret is written"
        );
        let ledger: Vec<Vec<u8>> = spec
            .mounted_secret_values()
            .into_iter()
            .map(|v| v.value)
            .collect();
        for secret in &written {
            let name = secret.metadata.name.clone().unwrap_or_default();
            assert!(name.starts_with("scarab-x-v-"), "{name}");
            let values = secret
                .string_data
                .iter()
                .flatten()
                .map(|(k, v)| (k.clone(), v.clone().into_bytes()))
                .chain(
                    secret
                        .data
                        .iter()
                        .flatten()
                        .map(|(k, v)| (k.clone(), v.0.clone())),
                );
            for (key, value) in values {
                if value == b"x-access-token" {
                    continue; // the forge username is not a credential
                }
                assert!(
                    ledger.contains(&value),
                    "{name}/{key} is written but not in the ledger: {}",
                    String::from_utf8_lossy(&value)
                );
            }
        }
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step_with_attempt("run-1", "push", "a1"),
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        assert!(pod_secret_names(&pod).contains(&registry_secret_name("scarab-x")));
    }

    /// The `ownSecrets` CEL expression of the chart's step Pod admission
    /// policy, as written in the template (it is not templated).
    fn admission_policy_own_secrets() -> String {
        let template = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../deploy/helm/scarab/templates/admission-policy.yaml"
        ))
        .expect("the admission policy template");
        let mut lines = template
            .lines()
            .skip_while(|l| l.trim() != "- name: ownSecrets")
            .skip(1);
        let header = lines.next().expect("the ownSecrets expression");
        assert_eq!(header.trim(), "expression: >-", "{header}");
        let indent = |l: &str| l.len() - l.trim_start().len();
        let base = indent(header);
        let expression = lines
            .take_while(|l| indent(l) > base)
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !expression.is_empty() && !expression.contains("{{"),
            "{expression}"
        );
        expression
    }

    /// RT-M3 (fcf59617, no cluster): the Secret names the chart's admission
    /// policy lets a step Pod mount, evaluated with the CEL interpreter for
    /// a Pod named `scarab-x`, are exactly the names a Pod this version
    /// builds with every credential and a workspace refers to, plus the four
    /// names a server before 0.7 wrote. Another Pod's `-v-` Secret is not
    /// one of them. Kills: a `-v-` name missing from the policy (every such
    /// Pod refused on upgrade); a new per-Pod Secret the policy does not
    /// know.
    #[test]
    fn the_admission_policy_allows_exactly_the_secrets_a_step_pod_mounts() {
        let program = cel::Program::compile(&admission_policy_own_secrets()).expect("CEL");
        let mut ctx = cel::Context::default();
        ctx.add_variable(
            "object",
            serde_json::json!({ "metadata": { "name": "scarab-x" } }),
        )
        .expect("bind object");
        let allowed: std::collections::BTreeSet<String> = serde_json::from_value(
            program
                .execute(&ctx)
                .expect("evaluates")
                .json()
                .expect("JSON"),
        )
        .expect("a list of names");

        let spec = credentialed_spec();
        let fetch = WorkspaceFetch {
            url: "http://depot".into(),
            token_secret: b"k".to_vec(),
            fetcher_image: "wsfetch".into(),
            helper_resources: Default::default(),
            cache_home: Default::default(),
        };
        let built = build_pod(
            "scarab-x",
            "ns",
            &step_with_attempt("run-1", "deploy", "a1"),
            &spec,
            Some(&ResultsEgress {
                sidecar_image: "egress".into(),
                base_url: "http://results".into(),
                token_secret: b"r".to_vec(),
            }),
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let pod = apply_placement(built, "deploy", &spec, &PlacementConfig::default()).unwrap();
        let mut expected = pod_secret_names(&pod);
        for referenced in &expected {
            assert!(
                allowed.contains(referenced),
                "the policy refuses {referenced}: {allowed:?}"
            );
        }
        expected.extend(
            ["secrets", "token", "registry", "oidc"]
                .iter()
                .map(|s| format!("scarab-x-{s}")),
        );
        assert_eq!(allowed, expected);
        assert!(!allowed.contains("scarab-y-v-secrets"));
        assert!(!allowed.iter().any(|n| !n.starts_with("scarab-x-")));
    }

    /// A fake API server for one scheduled, labelled Pod `pod` in
    /// `ci-steps`. Its `n`th GET answers with uid `uids[n]` (the last one
    /// repeats). Its log answers `hello\n` and then sends nothing while the
    /// connection stays open, as a follow over a half-open connection does.
    async fn fake_log_api(pod: String, uids: &'static [&'static str]) -> kube::Config {
        use axum::http::Uri;
        use futures::StreamExt as _;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = axum::Router::new().fallback(move |uri: Uri| {
            let gets = gets.clone();
            let pod = pod.clone();
            async move {
                if uri.path().ends_with("/log") {
                    let first = futures::stream::once(async {
                        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"hello\n"))
                    });
                    return axum::response::Response::new(axum::body::Body::from_stream(
                        first.chain(futures::stream::pending()),
                    ));
                }
                let n = gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let uid = uids[n.min(uids.len() - 1)];
                let body = serde_json::json!({
                    "apiVersion": "v1", "kind": "Pod",
                    "metadata": {
                        "name": pod, "namespace": "ci-steps", "uid": uid,
                        "labels": { VALUE_LEDGER_LABEL: "1" },
                    },
                    "spec": {
                        "nodeName": "node-1",
                        "containers": [{ "name": STEP_CONTAINER, "image": "busybox" }],
                    },
                });
                axum::response::Response::new(axum::body::Body::from(body.to_string()))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        kube::Config::new(format!("http://{addr}").parse().unwrap())
    }

    /// REV-m8: a followed log read over a connection that went half-open
    /// (bytes, then nothing, the connection still open) errors once no byte
    /// has come for the log read timeout, and the tail opens it again; it
    /// does not wait while the step runs. The timeout is 300 ms here, 5
    /// minutes in [`K8sExecutor::connect`]. Kills: the follow read through
    /// the client with no read timeout.
    #[tokio::test]
    async fn a_follow_that_goes_silent_errors_after_the_read_timeout() {
        let step = step_with_attempt("run-1", "build", "a1");
        let config = fake_log_api(pod_name(&step), &["u1"]).await;
        let exec =
            K8sExecutor::from_config("ci-steps", config, std::time::Duration::from_millis(300))
                .unwrap();
        let mut chunks = exec
            .log_stream(&step, LogFrom::Start)
            .await
            .expect("the log opens")
            .expect("a reader");
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), chunks.next_chunk())
            .await
            .expect("the first bytes")
            .expect("read")
            .expect("bytes");
        assert_eq!(first, b"hello\n");
        let silent = tokio::time::timeout(std::time::Duration::from_secs(10), chunks.next_chunk())
            .await
            .expect("the silent read errors instead of waiting");
        assert!(silent.is_err(), "{silent:?}");
    }

    /// RT-M3: the log is read from the Pod whose label was checked. A Pod
    /// deleted and made again between the label check and the log request
    /// (another uid on the GET after the open) is not read this time.
    /// Kills: the uid comparison after the open removed.
    #[tokio::test]
    async fn a_pod_replaced_after_the_label_check_is_not_read() {
        let step = step_with_attempt("run-1", "build", "a1");
        let config = fake_log_api(pod_name(&step), &["u1", "u2"]).await;
        let exec = K8sExecutor::with_client("ci-steps", kube::Client::try_from(config).unwrap());
        match exec.log_stream(&step, LogFrom::Start).await {
            Err(ExecError::Other(m)) => assert!(m.contains("was replaced"), "{m}"),
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("the replaced Pod's log was opened"),
        }
    }

    /// The log source state of a step container, a restartable sidecar and
    /// a Pod being deleted. Kills: a sidecar crash read as the end of its
    /// stream; `Ended` without the finish time.
    #[test]
    fn container_log_state_tells_a_restart_from_an_end() {
        use serde_json::{json, Value};
        let pod = |step: Value, sidecar: Value, deleting: bool| -> Pod {
            let mut p: Pod = serde_json::from_value(json!({
                "metadata": {"name": "p"},
                "status": {
                    "phase": "Running",
                    "containerStatuses": [step],
                    "initContainerStatuses": [sidecar],
                }
            }))
            .unwrap();
            if deleting {
                p.metadata.deletion_timestamp =
                    Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                        "2026-01-01T00:00:00Z".parse().unwrap(),
                    ));
            }
            p
        };
        let running = |name: &str, id: &str| {
            json!({"name": name, "ready": true, "restartCount": 0, "image": "i", "imageID": "",
                   "containerID": id, "state": {"running": {}}})
        };
        let ended = |name: &str, restarts: i32| {
            json!({"name": name, "ready": false, "restartCount": restarts, "image": "i",
                   "imageID": "", "containerID": "c2",
                   "state": {"terminated": {"exitCode": 0, "finishedAt": "2026-01-01T00:00:05Z",
                                            "containerID": "c2"}}})
        };
        let p = pod(ended("step", 0), running("service-0", "s1"), false);
        assert_eq!(
            container_log_state(&p, "step", false),
            LogSourceState::Ended {
                finished_at: scarab_engine::Timestamp(1_767_225_605_000),
                container_id: Some("c2".into())
            }
        );
        let p = pod(running("step", "c1"), ended("service-0", 1), false);
        assert_eq!(
            container_log_state(&p, "service-0", true),
            LogSourceState::Restarting
        );
        assert_eq!(
            container_log_state(&p, "step", false),
            LogSourceState::Running {
                container_id: Some("c1".into())
            }
        );
        // The step ended: a terminated sidecar has ended for good.
        let p = pod(ended("step", 0), ended("service-0", 0), false);
        assert!(matches!(
            container_log_state(&p, "service-0", true),
            LogSourceState::Ended { .. }
        ));
        // A Pod being deleted: the sidecar is not coming back.
        let p = pod(running("step", "c1"), ended("service-0", 0), true);
        assert!(matches!(
            container_log_state(&p, "service-0", true),
            LogSourceState::Ended { .. }
        ));
    }

    /// A read asks the API for the whole container log.
    #[test]
    fn a_read_asks_for_the_whole_log() {
        let start = follow_params("service-0", LogFrom::Start);
        assert!(start.follow);
        assert_eq!(start.tail_lines, None);
        assert_eq!(start.since_time, None);
        assert_eq!(start.since_seconds, None);
        assert_eq!(start.container.as_deref(), Some("service-0"));
    }

    /// The Pipeline check refuses a templated value on a `forge_token` Step
    /// under a name Scarab sets (`scarab_pipeline::scarab_sets_env`). That
    /// list is only right while it holds every `SCARAB_*` name this executor
    /// sets, in any container of the Pod.
    #[test]
    fn every_scarab_env_name_the_pod_sets_is_one_the_pipeline_check_knows() {
        let step = step_with_attempt("run-1", "build", "a1");
        let mut spec = busybox();
        spec.env.clear();
        spec.workspace_inputs = vec!["tree-a".into()];
        spec.oidc_token = Some("jwt".into());
        spec.secrets = vec!["TOKEN".into()];
        spec.resolved_secrets = scarab_engine::ResolvedSecrets(vec![("TOKEN".into(), "v".into())]);
        spec.artifacts = vec!["dist/*".into()];
        spec.cache = Some(scarab_engine::CacheConfig {
            dirs: vec!["target".into()],
            key: Some("k".into()),
            restore: vec![("target".into(), "tree-c".into())],
            ..Default::default()
        });
        let egress = ResultsEgress {
            base_url: "http://scarab-server".into(),
            token_secret: b"secret".to_vec(),
            sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
        };
        let fetch = sample_fetch();
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            Some(&egress),
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        );
        let ps = pod.spec.as_ref().unwrap();
        let names: Vec<String> = ps
            .containers
            .iter()
            .chain(ps.init_containers.iter().flatten())
            .flat_map(|c| c.env.iter().flatten())
            .map(|e| e.name.clone())
            .filter(|n| n.starts_with("SCARAB_"))
            .collect();
        for expected in [
            "SCARAB_RESULTS",
            "SCARAB_OIDC_TOKEN_FILE",
            "SCARAB_CACHE_ROOTS",
            "SCARAB_SECRETS",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "{expected} not set: {names:?}"
            );
        }
        let unknown: Vec<_> = names
            .iter()
            .filter(|n| !scarab_pipeline::scarab_sets_env(n))
            .collect();
        assert!(
            unknown.is_empty(),
            "add these to scarab_pipeline::SCARAB_SET_ENV: {unknown:?}"
        );
    }

    /// git-bug 2a79b73: the launch-resolved cache restore roots ride the
    /// best-effort `cache_roots` claim, never the required `roots` — a Depot
    /// replica that does not hold the Cache must not fail the Step's inputs.
    #[test]
    fn cache_restore_roots_are_claimed_as_cache_roots_not_inputs() {
        let step = step_with_attempt("run-1", "build", "a1");
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-a".into()];
        spec.cache = Some(scarab_engine::CacheConfig {
            dirs: vec!["target".into(), "dup".into()],
            key: Some("k".into()),
            restore: vec![
                ("target".into(), "tree-c".into()),
                ("dup".into(), "tree-a".into()),
            ],
            ..Default::default()
        });
        let claims = step_token_claims(&step, &spec, "a1".into(), 10);
        assert_eq!(claims.roots, vec!["tree-a".to_string()]);
        assert_eq!(claims.cache_roots, vec!["tree-c".to_string()]);
        // No cache: no cache claim, so the token keeps the old wire form.
        spec.cache = None;
        assert!(step_token_claims(&step, &spec, "a1".into(), 10)
            .cache_roots
            .is_empty());
    }

    /// git-bug 12e2f6b: with more than one Depot replica, the fetch init
    /// container (restores) and the egress helper (the drain's saves) both
    /// get the SAME home URL, chosen from the cache key; with one replica, or
    /// a step whose key did not resolve, neither gets one and the Pod is
    /// byte-for-byte what it was.
    #[test]
    fn the_cache_home_url_rides_the_fetch_and_drain_containers() {
        let step = step_with_attempt("run-1", "build", "a1");
        let mut spec = busybox();
        spec.workspace_inputs = vec!["tree-a".into()];
        spec.cache = Some(scarab_engine::CacheConfig {
            dirs: vec!["target".into()],
            key: Some("cache-key-1".into()),
            restore: vec![("target".into(), "tree-c".into())],
            ..Default::default()
        });
        let home_env = |fetch: &WorkspaceFetch, spec: &StepSpec| -> Vec<(String, Option<String>)> {
            let pod = build_pod(
                "scarab-x",
                "ns",
                &step,
                spec,
                None,
                DEFAULT_STEP_TIMEOUT_SECS,
                true,
                Some(fetch),
            );
            pod.spec
                .unwrap()
                .init_containers
                .unwrap_or_default()
                .into_iter()
                .flat_map(|c| {
                    let name = c.name.clone();
                    c.env
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|e| e.name == workspace_token::WORKSPACE_CACHE_URL_ENV)
                        .map(move |e| (name.clone(), e.value))
                })
                .collect()
        };

        let mut fetch = sample_fetch();
        fetch.cache_home =
            cache_home::CacheHome::new(3, "http://scarab-workspace-{ordinal}.ns.svc");
        let want = format!(
            "http://scarab-workspace-{}.ns.svc",
            cache_home::home_ordinal("cache-key-1", 3)
        );
        let got = home_env(&fetch, &spec);
        let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![WORKSPACE_INIT_CONTAINER, WORKSPACE_EGRESS_CONTAINER]
        );
        assert!(
            got.iter().all(|(_, v)| v.as_deref() == Some(want.as_str())),
            "{got:?}"
        );

        // git-bug efcec77: a restore found under the default branch's key
        // reads from that key's home, while the drain still saves to the
        // home of the Step's own key.
        let fallback = (0..)
            .map(|i| format!("fallback-key-{i}"))
            .find(|k| cache_home::home_ordinal(k, 3) != cache_home::home_ordinal("cache-key-1", 3))
            .unwrap();
        let mut from_fallback = spec.clone();
        from_fallback.cache.as_mut().unwrap().fallback_key = Some(fallback.clone());
        let fallback_home = format!(
            "http://scarab-workspace-{}.ns.svc",
            cache_home::home_ordinal(&fallback, 3)
        );
        assert_eq!(
            home_env(&fetch, &from_fallback),
            vec![
                (WORKSPACE_INIT_CONTAINER.to_string(), Some(fallback_home)),
                (WORKSPACE_EGRESS_CONTAINER.to_string(), Some(want.clone())),
            ]
        );

        // One Depot replica: no home, no env.
        let mut one = sample_fetch();
        one.cache_home = cache_home::CacheHome::new(1, "http://scarab-workspace-{ordinal}.ns.svc");
        assert!(home_env(&one, &spec).is_empty());
        // A key that did not resolve: no cache, no home.
        spec.cache.as_mut().unwrap().key = None;
        spec.cache.as_mut().unwrap().restore.clear();
        assert!(home_env(&fetch, &spec).is_empty());
    }

    #[test]
    fn build_pod_sets_the_step_deadline() {
        let step = step_with_attempt("run-1", "build", "a1");
        // Default: the global default deadline.
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        // git-bug cfb5edb: plus the provisioning deadline, because the
        // kubelet counts from the Pod's start and the timeout from the step's.
        assert_eq!(
            pod.spec.as_ref().unwrap().active_deadline_seconds,
            Some(i64::from(
                DEFAULT_STEP_TIMEOUT_SECS + scarab_engine::PROVISIONING_DEADLINE_SECS
            )),
        );
        // Authored `timeout:` overrides it (ADR-0047).
        let mut spec = busybox();
        spec.timeout_seconds = Some(120);
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            &spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        assert_eq!(
            pod.spec.as_ref().unwrap().active_deadline_seconds,
            Some(i64::from(120 + scarab_engine::PROVISIONING_DEADLINE_SECS))
        );
    }

    #[test]
    fn pod_state_fails_fast_on_terminal_waiting_reason() {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateWaiting, ContainerStatus, PodStatus,
        };

        // The kubelet's `message` alongside the reason — the sentence that says
        // WHICH image or WHICH setting, and the whole reason this fixture carries
        // one: a reason without its message is a diagnosis an operator cannot act
        // on (ADR-0068).
        let waiting_with = |reason: &str, message: Option<&str>| Pod {
            status: Some(PodStatus {
                // A stuck container keeps the Pod in Pending.
                phase: Some("Pending".into()),
                container_statuses: Some(vec![ContainerStatus {
                    name: "step".into(),
                    state: Some(ContainerState {
                        waiting: Some(ContainerStateWaiting {
                            reason: Some(reason.into()),
                            message: message.map(Into::into),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let waiting = |reason: &str| waiting_with(reason, None);

        // Un-recoverable container/image errors surface as a terminal failure so
        // the run does not hang forever (and the log tail stops retrying). The
        // class splits by whether re-running the identical spec could ever help.

        // Permanent config/admission rejections: fail fast as a developer
        // verdict (`Config`), never auto-retried (ADR-0047).
        for reason in [
            "CreateContainerConfigError",
            "CreateContainerError",
            "RunContainerError",
            "InvalidImageName",
        ] {
            assert_eq!(
                pod_state(&waiting(reason)),
                ExecState::Failed {
                    exit_code: None,
                    class: FailureClass::Config,
                    cause: Some(reason.to_string()),
                },
                "{reason} is a permanent config rejection, and names itself"
            );
        }

        // git-bug c87bc8e: an image whose USER is a name fails under the
        // non-root baseline. The failure keeps the kubelet's words and says
        // what to change: a numeric user. The image's user is not overridden.
        let named_user = "container has runAsNonRoot and image has non-numeric user \
                          (curl_user), cannot verify user is non-root (pod: \"scarab-x\", \
                          container: step)";
        let ExecState::Failed { class, cause, .. } = pod_state(&waiting_with(
            "CreateContainerConfigError",
            Some(named_user),
        )) else {
            panic!("a named USER is a terminal failure");
        };
        assert_eq!(class, FailureClass::Config);
        assert_eq!(
            cause.as_deref(),
            Some(
                format!("CreateContainerConfigError: {named_user} — {NUMERIC_USER_HINT}").as_str()
            )
        );
        assert!(NUMERIC_USER_HINT.contains("numeric"));
        // Any other config rejection carries no such hint.
        let ExecState::Failed { cause, .. } = pod_state(&waiting_with(
            "CreateContainerConfigError",
            Some("secret \"db\" not found"),
        )) else {
            panic!("terminal");
        };
        assert_eq!(
            cause.as_deref(),
            Some("CreateContainerConfigError: secret \"db\" not found")
        );

        // Image-pull failures may be a transient registry/network blip: the main
        // process never ran, so never-started infra — safe to bounded-auto-retry.
        for reason in ["ErrImagePull", "ImagePullBackOff"] {
            // The message names the image that could not be pulled. Without it
            // the operator is told only that "infra" failed, which on a demo box
            // is indistinguishable from a node being too small — the exact
            // confusion ADR-0068 exists to end.
            let message = "Back-off pulling image \"ghcr.io/acme/builder:v9\"";
            assert_eq!(
                pod_state(&waiting_with(reason, Some(message))),
                ExecState::Failed {
                    exit_code: None,
                    class: FailureClass::Infra {
                        never_started: true
                    },
                    cause: Some(format!("{reason}: {message}")),
                },
                "{reason} is (possibly transient) never-started infra, and names the image"
            );
        }

        // A benign transient wait (e.g. still pulling) stays Pending.
        assert_eq!(pod_state(&waiting("ContainerCreating")), ExecState::Pending);
        assert_eq!(pod_state(&waiting("PodInitializing")), ExecState::Pending);
    }

    /// One fixture per ADR-0047 classification rule.
    /// The observer's read of a Pod (ADR-0068). Pure over a fixture, like
    /// `pod_state` — the observer must never be able to change a verdict, and
    /// keeping this a total function of the Pod is what makes that structural
    /// rather than a promise.
    mod infra_condition {
        use super::*;
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateRunning, ContainerStateWaiting, ContainerStatus, Event,
            PodCondition, PodStatus,
        };
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

        fn pod(status: PodStatus) -> Pod {
            Pod {
                status: Some(status),
                ..Default::default()
            }
        }

        fn waiting(name: &str, reason: &str, message: Option<&str>) -> ContainerStatus {
            ContainerStatus {
                name: name.into(),
                state: Some(ContainerState {
                    waiting: Some(ContainerStateWaiting {
                        reason: Some(reason.into()),
                        message: message.map(Into::into),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }
        }

        /// A running Pod has nothing to narrate. This is the common case and it
        /// must stay silent, or the observer would append on every healthy step.
        #[test]
        fn a_running_pod_reports_no_condition() {
            let p = pod(PodStatus {
                phase: Some("Running".into()),
                container_statuses: Some(vec![ContainerStatus {
                    name: "step".into(),
                    state: Some(ContainerState {
                        running: Some(ContainerStateRunning { started_at: None }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            });
            assert_eq!(pod_infra_condition(&p), None);
        }

        /// The scheduler's verdict carries its message — "0/3 nodes are
        /// available: 3 Insufficient cpu" is the answer to the operator's actual
        /// question, and the reason alone is not.
        #[test]
        fn an_unschedulable_pod_reports_the_scheduler_message() {
            let p = pod(PodStatus {
                phase: Some("Pending".into()),
                conditions: Some(vec![PodCondition {
                    type_: "PodScheduled".into(),
                    status: "False".into(),
                    reason: Some("Unschedulable".into()),
                    message: Some("0/3 nodes are available: 3 Insufficient cpu.".into()),
                    ..Default::default()
                }]),
                ..Default::default()
            });
            let c = pod_infra_condition(&p).expect("a condition");
            assert_eq!(c.reason, "Unschedulable");
            assert_eq!(
                c.message.as_deref(),
                Some("0/3 nodes are available: 3 Insufficient cpu.")
            );
        }

        /// A scheduler rejection explains everything downstream of it, so it
        /// wins over a container that is merely still waiting to be created.
        #[test]
        fn the_scheduler_verdict_outranks_a_waiting_container() {
            let p = pod(PodStatus {
                phase: Some("Pending".into()),
                conditions: Some(vec![PodCondition {
                    type_: "PodScheduled".into(),
                    status: "False".into(),
                    reason: Some("Unschedulable".into()),
                    message: Some("insufficient memory".into()),
                    ..Default::default()
                }]),
                container_statuses: Some(vec![waiting("step", "ContainerCreating", None)]),
                ..Default::default()
            });
            assert_eq!(pod_infra_condition(&p).unwrap().reason, "Unschedulable");
        }

        /// A BENIGN wait is reported too. `ContainerCreating` has no terminal
        /// classifier at all, so a mount that never completes burns the full
        /// step timeout in silence today — making the waiting visible is the
        /// whole point. Deciding it is fatal remains `pod_state`'s job.
        #[test]
        fn a_benign_wait_is_still_narrated() {
            let p = pod(PodStatus {
                phase: Some("Pending".into()),
                container_statuses: Some(vec![waiting("step", "ContainerCreating", None)]),
                ..Default::default()
            });
            let c = pod_infra_condition(&p).expect("a benign wait is still a condition");
            assert_eq!(c.reason, "ContainerCreating");
            assert_eq!(c.message, None, "the kubelet often gives no message here");
        }

        /// An init container holds the Pod exactly as the step container does —
        /// the workspace fetcher and the clone step both run there, so missing
        /// them would blind the observer to a whole class of stall.
        #[test]
        fn an_init_container_wait_is_reported() {
            let p = pod(PodStatus {
                phase: Some("Pending".into()),
                init_container_statuses: Some(vec![waiting(
                    "scarab-workspace-fetch",
                    "ImagePullBackOff",
                    Some("Back-off pulling image \"ghcr.io/acme/wsfetch:v2\""),
                )]),
                ..Default::default()
            });
            let c = pod_infra_condition(&p).expect("a condition");
            assert_eq!(c.reason, "ImagePullBackOff");
            assert!(c.message.unwrap().contains("wsfetch:v2"));
        }

        fn warning(reason: &str, message: &str, seen: i64) -> Event {
            Event {
                type_: Some("Warning".into()),
                reason: Some(reason.into()),
                message: Some(message.into()),
                last_timestamp: Some(Time(
                    k8s_openapi::jiff::Timestamp::from_second(seen).unwrap(),
                )),
                ..Default::default()
            }
        }

        /// Seen on a real run: a Pod was `Unschedulable`, got a node, then sat in
        /// `PodInitializing` (no status message), and the observer reported
        /// `PodInitializing: 0/14 nodes are available …` because the stale
        /// `FailedScheduling` was still the Pod's newest Warning. Once the Pod
        /// is scheduled, scheduler events and events from before the binding
        /// are not its message.
        #[test]
        fn a_scheduled_pod_does_not_take_a_stale_scheduler_message() {
            let p = pod(PodStatus {
                phase: Some("Pending".into()),
                conditions: Some(vec![PodCondition {
                    type_: "PodScheduled".into(),
                    status: "True".into(),
                    last_transition_time: Some(Time(
                        k8s_openapi::jiff::Timestamp::from_second(1_000).unwrap(),
                    )),
                    ..Default::default()
                }]),
                init_container_statuses: Some(vec![waiting(
                    "scarab-workspace-fetch",
                    "PodInitializing",
                    None,
                )]),
                ..Default::default()
            });
            let condition = pod_infra_condition(&p).expect("a condition");
            assert_eq!(condition.reason, "PodInitializing");
            let bound = pod_scheduled_at(&p);
            assert!(bound.is_some(), "the binding time is read from the Pod");

            let scheduler = warning(
                "FailedScheduling",
                "0/14 nodes are available: 12 node(s) had untolerated taint(s).",
                990,
            );
            let earlier = warning("BackOff", "an event from before the binding", 995);
            assert_eq!(
                latest_warning_message(vec![scheduler.clone(), earlier], bound),
                None,
                "no Warning from after the binding: no message"
            );

            let mount = warning(
                "FailedMount",
                "MountVolume.SetUp failed for volume \"ws\"",
                1_010,
            );
            assert_eq!(
                latest_warning_message(vec![scheduler.clone(), mount], bound).as_deref(),
                Some("MountVolume.SetUp failed for volume \"ws\""),
                "a Warning after the binding is the message"
            );

            // While unscheduled the scheduler's event is the diagnosis.
            assert_eq!(
                latest_warning_message(vec![scheduler], None).as_deref(),
                Some("0/14 nodes are available: 12 node(s) had untolerated taint(s).")
            );
        }

        /// A backend message is bounded before it is stored. A `FailedScheduling`
        /// verdict enumerating every node of a large cluster is unbounded in
        /// principle, and this string is persisted and served on the API.
        #[test]
        fn an_enormous_message_is_truncated() {
            let huge = "x".repeat(MAX_MESSAGE_BYTES * 3);
            let p = pod(PodStatus {
                phase: Some("Pending".into()),
                container_statuses: Some(vec![waiting("step", "ErrImagePull", Some(&huge))]),
                ..Default::default()
            });
            let message = pod_infra_condition(&p).unwrap().message.unwrap();
            assert!(
                message.len() < MAX_MESSAGE_BYTES + 32,
                "message was not bounded: {} bytes",
                message.len()
            );
            assert!(message.ends_with("… (truncated)"));
        }

        /// Truncation cuts on a char boundary — a multi-byte codepoint spanning
        /// the limit must not panic or produce invalid UTF-8.
        #[test]
        fn truncation_never_splits_a_codepoint() {
            let m = "é".repeat(MAX_MESSAGE_BYTES);
            let out = truncate_message(&m);
            assert!(out.ends_with("… (truncated)"));
            assert!(out.is_char_boundary(out.len()));
        }
    }

    mod failure_classification {
        use super::*;
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateRunning, ContainerStateTerminated, ContainerStatus,
            PodCondition, PodStatus,
        };

        fn class_of(pod: &Pod) -> FailureClass {
            match pod_state(pod) {
                ExecState::Failed { class, .. } => class,
                other => panic!("expected Failed, got {other:?}"),
            }
        }

        fn failed_pod(reason: Option<&str>, container: Option<ContainerStatus>) -> Pod {
            Pod {
                status: Some(PodStatus {
                    phase: Some("Failed".into()),
                    reason: reason.map(String::from),
                    container_statuses: container.map(|c| vec![c]),
                    ..Default::default()
                }),
                ..Default::default()
            }
        }

        fn terminated(exit_code: i32, reason: Option<&str>) -> ContainerStatus {
            ContainerStatus {
                name: STEP_CONTAINER.into(),
                state: Some(ContainerState {
                    terminated: Some(ContainerStateTerminated {
                        exit_code,
                        reason: reason.map(String::from),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }
        }

        #[test]
        fn deadline_exceeded_is_timeout() {
            let pod = failed_pod(Some("DeadlineExceeded"), Some(terminated(137, None)));
            assert_eq!(class_of(&pod), FailureClass::Timeout);
        }

        /// git-bug cfb5edb: the Pod deadline covers provisioning as well as
        /// the step, so a Pod killed at it before its step container ran
        /// never started; its timeout was not used.
        #[test]
        fn deadline_exceeded_before_the_step_ran_is_never_started_infra() {
            let pod = failed_pod(Some("DeadlineExceeded"), None);
            assert_eq!(
                class_of(&pod),
                FailureClass::Infra {
                    never_started: true
                }
            );
        }

        #[test]
        fn oom_kill_is_post_start_infra_despite_exit_code() {
            let pod = failed_pod(None, Some(terminated(137, Some("OOMKilled"))));
            assert_eq!(
                class_of(&pod),
                FailureClass::Infra {
                    never_started: false
                },
                "the platform killed the process — not the step's verdict"
            );
        }

        #[test]
        fn evicted_while_running_is_post_start_infra() {
            // An evicted Pod whose step container had started (terminated state
            // exists) — a side effect may have occurred.
            let pod = failed_pod(Some("Evicted"), Some(terminated(137, None)));
            assert_eq!(
                class_of(&pod),
                FailureClass::Infra {
                    never_started: false
                }
            );
        }

        #[test]
        fn evicted_before_start_is_never_started_infra() {
            // Evicted with no container ever started: no side effect possible.
            let pod = failed_pod(Some("Evicted"), None);
            assert_eq!(
                class_of(&pod),
                FailureClass::Infra {
                    never_started: true
                }
            );
        }

        #[test]
        fn verdictless_failed_snapshot_defers_classification() {
            // phase=Failed but the kubelet hasn't written the verdict yet (no
            // reason, no exit code, no terminated state) — classification is
            // deferred to the next poll rather than misread (observed on k3s
            // enforcing activeDeadlineSeconds).
            let pod = failed_pod(None, None);
            assert_eq!(pod_state(&pod), ExecState::Pending);
        }

        /// git-bug cfb5edb: the same deferred snapshot of a step that DID run
        /// (here the kubelet lost the container) reports Running, not
        /// Pending. Pending tells the engine the step never started, and an
        /// attempt still Pending at its provisioning deadline is retried
        /// automatically as never started, so a step that ran would run
        /// again.
        #[test]
        fn a_deferred_snapshot_of_a_step_that_ran_reports_running() {
            let pod = failed_pod(None, Some(terminated(137, Some("ContainerStatusUnknown"))));
            assert_eq!(pod_state(&pod), ExecState::Running);
        }

        #[test]
        fn running_container_counts_as_started() {
            // Failed phase but the container status still shows `running`
            // (point-in-time race): post-start.
            let container = ContainerStatus {
                name: STEP_CONTAINER.into(),
                state: Some(ContainerState {
                    running: Some(ContainerStateRunning::default()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let pod = failed_pod(Some("Evicted"), Some(container));
            assert_eq!(
                class_of(&pod),
                FailureClass::Infra {
                    never_started: false
                }
            );
        }

        #[test]
        fn unschedulable_is_never_started_infra() {
            let pod = Pod {
                status: Some(PodStatus {
                    phase: Some("Pending".into()),
                    conditions: Some(vec![PodCondition {
                        type_: "PodScheduled".into(),
                        status: "False".into(),
                        reason: Some("Unschedulable".into()),
                        message: Some("0/3 nodes are available: 3 Insufficient cpu.".into()),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            assert_eq!(
                pod_state(&pod),
                ExecState::Failed {
                    exit_code: None,
                    class: FailureClass::Infra {
                        never_started: true
                    },
                    // The scheduler's own message, carried through verbatim: it
                    // is the answer to "why", and the class alone is not.
                    cause: Some(
                        "Unschedulable: 0/3 nodes are available: 3 Insufficient cpu.".into()
                    ),
                }
            );
        }

        /// git-bug 1166c30: on a node pool scaled to zero the scheduler calls
        /// every new Pod Unschedulable until the autoscaler's node joins. The
        /// Pod waits out its grace (counted from PodScheduled=False), then
        /// fails with the scheduler's message as before. No grace stamped (a
        /// Pod from before the setting) or a grace of 0 fails at once.
        #[test]
        fn an_unschedulable_pod_waits_out_its_grace_for_a_new_node() {
            use k8s_openapi::api::core::v1::ContainerStateWaiting;
            const NOW: i64 = 1_800_000_000;
            let at = |s: i64| {
                k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    k8s_openapi::jiff::Timestamp::from_second(s).expect("valid timestamp"),
                )
            };
            let waiting = |since: Option<i64>, grace: Option<&str>| {
                let mut pod = Pod {
                    status: Some(PodStatus {
                        phase: Some("Pending".into()),
                        conditions: Some(vec![PodCondition {
                            type_: "PodScheduled".into(),
                            status: "False".into(),
                            reason: Some("Unschedulable".into()),
                            message: Some(
                                "0/9 nodes are available: 9 node(s) had untolerated taint(s)."
                                    .into(),
                            ),
                            last_transition_time: since.map(at),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                pod.metadata.creation_timestamp = Some(at(NOW - 1_000));
                if let Some(g) = grace {
                    pod.metadata.annotations =
                        Some([(ANNOTATION_UNSCHEDULABLE_GRACE.into(), g.into())].into());
                }
                pod
            };
            let failed = |s: ExecState| matches!(s, ExecState::Failed { .. });

            // Within the grace: still Pending, through both verdict paths.
            let fresh = waiting(Some(NOW - 30), Some("300"));
            assert_eq!(results_settled_state(&fresh, NOW), ExecState::Pending);
            assert_eq!(settled_state(&fresh, true, NOW), ExecState::Pending);
            // Past it: the scheduler's message, as before.
            match results_settled_state(&waiting(Some(NOW - 301), Some("300")), NOW) {
                ExecState::Failed { cause, .. } => assert_eq!(
                    cause.as_deref(),
                    Some("Unschedulable: 0/9 nodes are available: 9 node(s) had untolerated taint(s).")
                ),
                other => panic!("expected Failed, got {other:?}"),
            }
            // No transition time: counted from the Pod's creation (NOW-1000).
            assert!(failed(results_settled_state(
                &waiting(None, Some("300")),
                NOW
            )));
            assert_eq!(
                results_settled_state(&waiting(None, Some("1200")), NOW),
                ExecState::Pending
            );
            // No grace stamped, an unreadable one, or 0: fails at once.
            for grace in [None, Some("soon"), Some("0")] {
                assert!(
                    failed(results_settled_state(&waiting(Some(NOW - 1), grace), NOW)),
                    "{grace:?}"
                );
            }
            // Another terminal Pending reason is not held by the grace.
            let mut bad_image = waiting(Some(NOW - 1), Some("300"));
            bad_image.status.as_mut().unwrap().container_statuses = Some(vec![ContainerStatus {
                name: STEP_CONTAINER.into(),
                state: Some(ContainerState {
                    waiting: Some(ContainerStateWaiting {
                        reason: Some("InvalidImageName".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }]);
            assert!(failed(results_settled_state(&bad_image, NOW)));
        }

        #[test]
        fn scheduled_pending_pod_stays_pending() {
            // PodScheduled=True (or no verdict yet) must NOT fail the step.
            let pod = Pod {
                status: Some(PodStatus {
                    phase: Some("Pending".into()),
                    conditions: Some(vec![PodCondition {
                        type_: "PodScheduled".into(),
                        status: "True".into(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            assert_eq!(pod_state(&pod), ExecState::Pending);
        }
    }

    /// The drain's completeness guard (git-bug `a3e7845`).
    ///
    /// These are unit tests of [`strip_stream_sentinel`] and [`framed_command`]
    /// rather than of a live drain, and that is the point: the hazard is not a
    /// Kubernetes behaviour, it is that **a truncated tar is a valid tar**. Prove
    /// that once, in-process, and the guard that stands in front of it is pinned
    /// for every caller. The live tier's job is the wiring, not the arithmetic.
    mod stream_framing {
        use super::*;

        /// One tar entry: a 512-byte header plus its payload padded to 512, for the
        /// sub-512-byte files below. Cutting the stream at a multiple of this is
        /// cutting it at a record boundary, which is what a killed `tar` does.
        const ENTRY_BYTES: usize = 1024;

        /// A tar of three small files, entries appended in a KNOWN order so the
        /// truncation offsets below are arithmetic rather than guesswork.
        fn tar_of_three_files() -> Vec<u8> {
            let mut builder = tar::Builder::new(Vec::new());
            for name in ["a.txt", "b.txt", "c.txt"] {
                let body = format!("contents of {name}\n").into_bytes();
                let mut header = tar::Header::new_gnu();
                header.set_path(name).expect("path");
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append(&header, body.as_slice()).expect("append");
            }
            builder.into_inner().expect("finish")
        }

        fn unpack_count(bytes: &[u8]) -> Result<usize, String> {
            let out = tempfile::tempdir().expect("tmp");
            unpack_dir(bytes, out.path())?;
            Ok(std::fs::read_dir(out.path())
                .expect("read_dir")
                .filter_map(Result::ok)
                .filter(|e| e.path().is_file())
                .count())
        }

        /// THE HAZARD, demonstrated rather than asserted about. A tar stream cut at
        /// a 512-byte record boundary — an OOM-killed egress container, node
        /// pressure, a `SIGPIPE` — unpacks **without error** into a tree that is
        /// missing files. Nothing downstream can tell that apart from a small
        /// workspace: `Cas::ingest` hashes what it is given, and the Attempt
        /// publishes it as its authoritative snapshot with a green verdict.
        ///
        /// If this test ever starts failing because the `tar` crate learned to
        /// reject a short archive, that is good news — but the guard below is what
        /// this codebase relies on, not that.
        #[test]
        fn a_truncated_tar_unpacks_into_a_partial_tree_without_erroring() {
            let full = tar_of_three_files();
            assert_eq!(unpack_count(&full), Ok(3), "the whole archive has 3 files");

            // Keep the first entry's header + payload and nothing else.
            assert!(full.len() > ENTRY_BYTES);
            let truncated = full[..ENTRY_BYTES].to_vec();

            let partial = unpack_count(&truncated).expect(
                "a truncated tar is a VALID tar to the reader — this is the silent data loss",
            );
            assert!(
                partial < 3,
                "the truncated stream must have produced fewer files than it claimed to carry, \
                 got {partial}"
            );
        }

        /// The regression test for `a3e7845`: the same truncated stream, now framed,
        /// is refused **before** anything unpacks it. Fail-closed — the caller turns
        /// this into a transient drive error, which withholds the verdict rather
        /// than publishing a partial root.
        #[test]
        fn a_truncated_capture_is_rejected_before_it_can_be_unpacked() {
            let sentinel = stream_sentinel();
            let full = tar_of_three_files();
            // What the wire delivers when `tar` dies partway: a prefix of the
            // payload, and — because `framed_command` joins with `&&` — no
            // sentinel, because `printf` never ran.
            let truncated = full[..ENTRY_BYTES].to_vec();

            let err = strip_stream_sentinel(truncated, &sentinel)
                .expect_err("an unterminated stream must not be handed back as a payload");
            assert!(
                err.contains("incomplete"),
                "the error must name the reason: {err}"
            );
        }

        /// An empty capture is the same defect, not a benign empty workspace: a
        /// drain that produced nothing at all still owes its sentinel.
        #[test]
        fn an_empty_capture_is_rejected() {
            let sentinel = stream_sentinel();
            assert!(strip_stream_sentinel(Vec::new(), &sentinel).is_err());
        }

        /// A complete capture yields the payload byte-for-byte — the sentinel is
        /// framing, and must not survive into the bytes that get unpacked.
        #[test]
        fn a_complete_capture_round_trips_to_the_exact_payload() {
            let sentinel = stream_sentinel();
            let payload = tar_of_three_files();
            let mut wire = payload.clone();
            wire.extend_from_slice(sentinel.as_bytes());

            let stripped = strip_stream_sentinel(wire, &sentinel).expect("complete");
            assert_eq!(stripped, payload);
            assert_eq!(unpack_count(&stripped), Ok(3));
        }

        /// A sentinel that merely *appears* in the payload proves nothing: the guard
        /// is about the stream's END. (Contrived — the marker is unique per exec —
        /// but it is the property being claimed, so it is the property tested.)
        #[test]
        fn a_sentinel_in_the_middle_does_not_satisfy_the_guard() {
            let sentinel = stream_sentinel();
            let mut wire = sentinel.as_bytes().to_vec();
            wire.extend_from_slice(b"...more bytes were still arriving...");
            assert!(strip_stream_sentinel(wire, &sentinel).is_err());
        }

        /// The `&&` is the mechanism, so it is asserted: a shape that ran `printf`
        /// unconditionally would emit a sentinel for a `tar` that had just died,
        /// which is precisely the bug wearing the fix's clothes.
        #[test]
        fn the_framed_command_emits_the_sentinel_only_on_success() {
            let framed = framed_command("tar -cf - -C /workspace .", "__mark__");
            assert_eq!(
                framed, "tar -cf - -C /workspace . && printf '%s' '__mark__'",
                "the payload command must gate the sentinel"
            );
            assert!(!framed.contains(';'), "`;` would run printf regardless");
        }

        /// Unique per call: a leftover sentinel from an earlier exec on the same Pod
        /// must never be able to vouch for this one's stream.
        #[test]
        fn sentinels_are_unique_per_capture() {
            let a = stream_sentinel();
            let b = stream_sentinel();
            assert_ne!(a, b);
            // Shell-safe inside the single quotes `framed_command` puts them in.
            for s in [&a, &b] {
                assert!(
                    s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'),
                    "{s} must not need shell quoting"
                );
            }
        }
    }
}
