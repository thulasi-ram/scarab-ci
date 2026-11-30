//! # scarab-server — the dogfooded REST API + composition root.
//!
//! Code-first `axum` + `utoipa` (ADR-0012): the Rust request/response types are
//! the source of truth and OpenAPI is generated from them. The pipeline request
//! schema **is** the IR subset (ADR-0009) — [`PipelineDto`]/[`StepDto`] mirror
//! `scarab_pipeline`'s `PipelineIr`/`StepSpec`, so the one type system runs from
//! IR → API → generated clients. SSE (not WebSockets) carries server→client
//! streams (ADR-0012); `/logs` tails the run's append-only event log (ADR-0013).
//!
//! Handlers speak only the `Db` port, so the same code serves any adapter. The
//! background scheduler loop and full converged wiring land in the next slice.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router};
use futures::stream::{self, BoxStream, Stream, StreamExt};
use futures::SinkExt;
use serde::{Deserialize, Serialize};
use utoipa::{OpenApi, ToSchema};
use uuid::Uuid;

/// Mint a fresh internal run id (ADR-0057 amendment). The single source of run
/// ids: an opaque, unguessable **UUIDv7** whose hex string is lexicographically
/// time-sortable, so the `runs` TEXT primary key keeps insert locality (v4 was
/// fully random — index fragmentation). v7 embeds wall-clock time, so it lives
/// here in the server (infra) rather than the engine, which sources time only
/// via the `Clock` port. Session/CSRF/state ids stay v4 — they aren't keys.
fn new_run_id() -> RunId {
    RunId(Uuid::now_v7().to_string())
}

/// The id of the Run `event` starts for the pipeline at `path`. A follow-up
/// (`on: upstream:`) gets an id derived from its upstream Run, the verdict
/// and the pipeline, so a redelivered `run_finished` finds the Run it already
/// started instead of starting a second one (git-bug 149b4db). It keeps the
/// v7 layout, dated by the upstream Run's id. Every other Run gets a new id.
fn run_id_for(event: &scarab_forge::Event, path: &str) -> RunId {
    use sha2::{Digest, Sha256};
    let scarab_forge::Event::Upstream {
        run,
        generation,
        status,
        ..
    } = event
    else {
        return new_run_id();
    };
    let digest = Sha256::digest(format!("upstream:{run}:g{generation}:{status}:{path}"));
    let mut bytes = [0u8; 10];
    bytes.copy_from_slice(&digest[..10]);
    let millis = Uuid::parse_str(run)
        .ok()
        .and_then(|u| u.get_timestamp())
        .map(|t| {
            let (secs, nanos) = t.to_unix();
            secs * 1000 + u64::from(nanos) / 1_000_000
        })
        .unwrap_or(0);
    RunId(
        uuid::Builder::from_unix_timestamp_millis(millis, &bytes)
            .into_uuid()
            .to_string(),
    )
}

use scarab_engine::{
    AttemptId, Clock, ConcurrencyPolicy, Db, DbError, EventKind, EventPayload, RerunError, RunId,
    RunStatus, StepId, StepSpec, StepStatus, Timestamp, EVENT_VERSION, MAX_DELIVERY_ATTEMPTS,
    RUN_STATUS_CHANGED,
};
use scarab_identity::{Action, Principal, Session};

/// ADR-0072: the CredentialBroker's plugin-facing router — its own listener,
/// not part of the public API.
pub mod base;
pub mod broker;
pub mod config;
pub mod connections_config;
pub mod converged;
pub mod depot_expiry;
pub mod followups;
pub mod forge_router;
pub mod forge_token;
pub mod infra_observer;
pub mod libraries;
pub mod library_fetch;
pub mod log_ledger;
pub mod log_stream;
pub mod log_tail;
pub mod logs;
pub mod metrics;
pub mod oauth;
pub mod oidc;
/// ADR-0071: the minimal org-level Environment — its admin/read API.
pub mod org_environments;
pub mod people;
/// Plugins (ADR-0072, ADR-0086): installations, the CredentialBroker's own
/// listener, PluginApi, endpoints and their OAuth server, the runtime loop.
pub mod plugin;
/// ADR-0075: the Policy API — org Policies, Project typed settings, the
/// decision logs and the policy test API.
pub mod policies;
mod policy_checkpoints;
mod redact;
mod refused_runs;
pub mod retention;
mod routes;
/// Slice b, criterion 5: the Run page's gate resolution per step.
mod run_gate_view;
pub mod run_origin;
pub mod schedules;
#[doc(hidden)]
pub mod test_support;
pub use routes::route_table;
pub use step_up::guard::RouteEntry;
/// An org's Fork Run approval setting (ADR-0086 §9).
pub mod fork_run_approval;
pub mod secret_executor;
pub mod secret_match;
pub mod step_path;
pub mod step_pods;
pub mod step_up;
/// `--role workspace`: the ADR-0061 workspace service. Its own router, its own
/// `/readyz`, and NO durable core — see the module docs.
pub mod workspaced;

pub use infra_observer::{live_fences, InfraObserver};
pub use log_ledger::{build_executor_stack, RedactionLedgerExecutor};
pub use log_tail::{pump_log_stream, LogTailer};
pub use logs::LogService;
pub use secret_executor::SecretInjectingExecutor;

/// The cold-tier Workspace-Snapshot retention default, in days — mirrors
/// `config::Config::retention_workspace_days`'s default so a hand-built
/// [`AppState`] and a booted server quote the same promise.
pub const DEFAULT_SNAPSHOT_RETENTION_DAYS: u32 = 14;

/// A wall-clock [`Clock`] for production wiring (tests inject `FakeClock`).
pub struct SystemClock;

#[async_trait]
impl Clock for SystemClock {
    async fn now(&self) -> Timestamp {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Timestamp(ms)
    }

    async fn sleep(&self, ms: u64) {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }
}

/// Shared handler state: the durable store, a clock, and the log pipeline.
#[derive(Clone)]
pub struct AppState {
    pub db: Arc<dyn Db>,
    pub clock: Arc<dyn Clock>,
    pub logs: Arc<LogService>,
    /// HMAC secret for verifying inbound GitHub webhooks (ADR-0032). `None`
    /// disables the ingest endpoint (rejects with 401).
    pub github_webhook_secret: Option<Vec<u8>>,
    /// HMAC secret for verifying inbound Forgejo webhooks (ADR-0046 — each
    /// forge endpoint binds its own secret). `None` disables `/webhooks/forgejo`.
    pub forgejo_webhook_secret: Option<Vec<u8>>,
    /// The ForgeConnection registry (ADR-0046): RepoRef→Project resolution,
    /// installation auto-registration, and the webhook delivery-id replay
    /// guard. `None` skips dedup/registration (dev without a registry).
    pub connections: Option<Arc<dyn scarab_forge::ForgeConnectionStore>>,
    /// The forge port used to read in-repo `.scarab` config on a trigger. `None`
    /// means the webhook ingest can verify+normalize but not start config-driven
    /// runs.
    pub forge: Option<Arc<dyn scarab_forge::ForgePort>>,
    /// Builds the adapter for a **specific connection** (ADR-0060) — what the
    /// onboarding endpoints need, because enumerating a credential's repos and
    /// registering a hook both apply to a connection with nothing bound yet, so
    /// `forge`'s repo-routed resolution has nothing to route on. `None` falls back
    /// to [`forge`](AppState::forge), which is what a test wiring a single fake
    /// adapter wants.
    pub forge_adapters: Option<Arc<dyn scarab_forge::ForgeAdapters>>,
    /// The cron schedule index and fired slots (git-bug 5d5fc8a). `None`
    /// keeps `on: cron:` Pipelines from firing: no index is written on a
    /// push and the scheduler loop is not started.
    pub schedules: Option<Arc<dyn scarab_engine::ScheduleStore>>,
    /// Login provider (OAuth/OIDC). `None` leaves `/v1/auth/login` disabled.
    pub auth: Option<Arc<dyn scarab_identity::Authenticator>>,
    /// Session store. When `None`, API authz is **disabled** (dev/test default —
    /// every request is allowed); when `Some`, run endpoints require a valid
    /// session with a sufficient role.
    pub sessions: Option<Arc<dyn scarab_identity::SessionStore>>,
    /// Issued API tokens (ADR-0049 amendment) — the credential a machine can
    /// hold. `None` leaves `/v1/orgs/{org}/tokens` disabled and makes any
    /// `scarab_pat_…` bearer a 401: an unwired store must refuse tokens, never
    /// fall through to treating one as a session id.
    pub api_tokens: Option<Arc<dyn scarab_identity::ApiTokenStore>>,
    /// Calls by API token not yet added to the stored count (git-bug
    /// a4cb94f). Shared by every clone of this state, so one process counts
    /// once; written by [`flush_api_token_uses`].
    pub api_token_uses: Arc<ApiTokenUses>,
    /// Org-level Environment governance (ADR-0071 §2, §3, §8): what admits
    /// and governs every Deploy Run — eligibility, effective protection,
    /// privilege grants — at Run creation, at gate approval and at secret
    /// launch. `main.rs` always wires it. `None` is a hand-built state only (a
    /// test or the inline stack): deploys are then admitted as an undefined
    /// environment was before ADR-0071, and the per-repo environment reads
    /// answer 404.
    pub environment_governance: Option<Arc<dyn scarab_project::EnvironmentGovernanceStore>>,
    /// Stored Policies and their decisions (ADR-0075). Admission consults
    /// the `run.create` Policies through it. `main.rs` always wires it; `None`
    /// (a hand-built state) consults no Policies, as before ADR-0075.
    pub policies: Option<Arc<dyn scarab_policy::store::PolicyStore>>,
    /// Installed libraries, their versions and yanks (ADR-0076). Compiling
    /// resolves `lib:` targets through it, and admission, launch and gate
    /// release refuse yanked versions. `None` (a hand-built state) resolves
    /// no `lib:` target and disables `/v1/orgs/{org}/libraries` (404).
    pub libraries: Option<Arc<dyn scarab_policy::library::LibraryStore>>,
    /// Reads a library from a public forge (ADR-0076 §4). `None`: only
    /// installs through a ForgeConnection work.
    pub library_fetcher: Option<Arc<dyn library_fetch::AnonymousFetcher>>,
    /// The converged driver's health (git-bug afa9f07), read by `/livez`.
    /// `None` where this process runs no driver.
    pub driver_health: Option<Arc<converged::DriverHealth>>,
    /// Org-level Environments (ADR-0071, MMP step 1). `None` disables
    /// `/v1/orgs/{org}/environments[/{env}]` (404).
    pub org_environments: Option<Arc<dyn scarab_project::OrgEnvironmentStore>>,
    /// The PluginInstallation registry (ADR-0072). `None` disables the plugin
    /// endpoints (404) and the broker's authenticated routes.
    pub plugins: Option<Arc<dyn scarab_plugin::PluginStore>>,
    /// The same registry on the broker's **own small connection pool**
    /// (ADR-0072, red-team F-1): whatever plugins send, they can exhaust
    /// only that pool — answered 503 — never the one the API, the engine
    /// and an admin's kill switch use. `None` = the broker uses `plugins`
    /// (a hand-built state).
    pub broker_plugins: Option<Arc<dyn scarab_plugin::PluginStore>>,
    /// PluginApi's DelegatedCallerHandles and its journal (ADR-0086 §3,
    /// §4), on the broker's own pool when the server wires one. `None`:
    /// every PluginApi call is a 401.
    pub delegated_calls: Option<Arc<dyn scarab_plugin::DelegatedCallStore>>,
    /// How many entries the CredentialBroker's journal queue holds between
    /// the read proxy and its writer (ADR-0072 §5). Full, the proxy refuses
    /// to forward (503) rather than forward what it cannot journal.
    pub broker_journal_queue: usize,
    /// Whether the read proxy may connect to a loopback address. Off: a
    /// bound destination that is or resolves to loopback is refused. Only a
    /// test whose fake upstream listens on 127.0.0.1 turns it on.
    pub broker_upstream_loopback_allowed: bool,
    /// The endpoint's request limits on this replica (ADR-0086 §4).
    pub plugin_endpoint_limits: Arc<plugin::endpoint::PluginEndpointLimits>,
    /// Tests only: the base URL every installation's endpoint Service is
    /// reached at, instead of its Service in the plugin namespace. Never set
    /// from configuration.
    pub plugin_endpoint_upstream_override: Option<String>,
    /// The OAuth authorization server's records (ADR-0086 §7). `None`, or
    /// `oauth_refresh_key` `None`: the server is off and its routes 404.
    pub oauth: Option<Arc<dyn scarab_identity::OAuthStore>>,
    /// The key refresh secrets are derived with (`SCARAB_OAUTH_REFRESH_KEY`).
    pub oauth_refresh_key: Option<Arc<Vec<u8>>>,
    /// Proves who calls the broker (ADR-0072 §11): TokenReview in production
    /// (slice d2), static dev tokens under `SCARAB_DEV_INSECURE`. `None` makes
    /// every authenticated broker call a 401 — nothing proven, nothing taken.
    pub plugin_tokens: Option<Arc<dyn scarab_plugin::PluginTokenVerifier>>,
    /// Proves which plugin calls the gate API (ADR-0076 §7): TokenReview for
    /// the audience `scarab-api` in production, static dev tokens under
    /// `SCARAB_DEV_INSECURE`. `None`: no plugin can list or resolve a gate.
    pub plugin_api_tokens: Option<Arc<dyn scarab_plugin::PluginTokenVerifier>>,
    /// Whether installs are on, the plugin namespace and the dev tag knob.
    /// Off by default.
    pub plugin_policy: Arc<plugin::policy::PluginPolicy>,
    /// "Intentionally unset" markers for the secret coverage matrix (ADR-0037 D).
    /// Advisory annotations only — `None` disables marking, and the matrix simply
    /// reports nothing silenced. Never consulted on a run path.
    pub secret_coverage: Option<Arc<dyn scarab_project::SecretCoverageStore>>,
    /// The OIDC issuer. When set, serves JWKS + discovery for keyless federation.
    pub oidc: Option<Arc<oidc::Rs256Issuer>>,
    /// HMAC secret for external-gate release tokens (ADR-0034). `None` disables
    /// the token-release endpoint (rejects with 404).
    pub gate_token_secret: Option<Vec<u8>>,
    /// Secret store (envelope-encrypted, ADR-0014). `None` disables the secrets
    /// management endpoints.
    pub secrets: Option<Arc<dyn scarab_secrets::SecretProvider>>,
    /// HMAC secret for the fence-scoped step-results ingest token (ADR-0042).
    /// `None` disables the results-ingest endpoint (rejects with 404). Shared with
    /// the k8s executor, which mints the per-step token the egress sidecar presents.
    pub results_token_secret: Option<Vec<u8>>,
    /// The artifact blob store (ADR-0052): serves downloads. `None` disables
    /// the artifact endpoints (404).
    pub artifact_store: Option<Arc<dyn scarab_storage::ObjectStore>>,
    /// The workspace content-addressed store (ADR-0029): reads a step's output
    /// snapshot for the read-only workspace browser. `None` disables the
    /// workspace-browse endpoints (404) — e.g. the local executor doesn't
    /// snapshot workspaces.
    pub workspace_cas: Option<Arc<dyn scarab_storage::Cas>>,
    /// The `Cas` handle the rerun-widening oracle answers over (git-bug 4afaa3e,
    /// amendment F1). Unlike `workspace_cas` — the Browse/GC read handle, whose
    /// tiered composition falls through to cold on ANY warm error — this one
    /// must let a warm-leg error PROPAGATE: the control plane's warm leg is the
    /// Depot (warm cache + pack index), so during a Depot outage a fall-through
    /// read consults only loose cold objects and answers a definitive NotFound
    /// for packed content — laundering an outage into "expired" and widening a
    /// rerun back to `clone`. With the error surfaced, `CasSnapshots`' "a
    /// transient error is not proof of expiry" guard assumes present instead.
    /// `None` = fall back to `workspace_cas` (correct where the two coincide,
    /// e.g. a cold-only deployment with no warm leg to launder).
    pub widening_cas: Option<Arc<dyn scarab_storage::Cas>>,
    /// The step attacher (debug shell): opens an interactive TTY into a running
    /// step's Pod. `None` disables the attach endpoint (404) — only the k8s
    /// executor can exec; the local executor runs no Pods.
    pub attacher: Option<Arc<dyn scarab_executor_k8s::StepAttacher>>,
    /// The debug-pod launcher: reproduces a finished step in a fresh ephemeral
    /// Pod (its image + re-materialized workspace snapshot) to shell into.
    /// `None` disables the debug-pod endpoint (404) — k8s executor only.
    pub debug_launcher: Option<Arc<dyn scarab_executor_k8s::DebugLauncher>>,
    /// The built SPA's dist directory (ADR-0054). `Some` serves the web UI at
    /// `/` with an SPA fallback — same-origin with the API, so no CORS layer
    /// exists or is needed. `None` (dev) leaves non-API paths 404.
    pub ui_dir: Option<std::path::PathBuf>,
    /// Scoped role bindings (ADR-0049 C2): the native RBAC model authorize()
    /// consults per request against the path's Org/Project. `None` = only the
    /// principal's flat global roles decide (the C1 bootstrap).
    pub rbac: Option<Arc<dyn scarab_identity::RbacStore>>,
    /// Principals and their pinned provider identities (ADR-0069). `Some` makes
    /// every admin-typed subject (a grant, an approver) resolve to a Principal
    /// that exists; `None` (dev/tests) leaves typed strings unchecked.
    pub identities: Option<Arc<dyn scarab_identity::IdentityStore>>,
    /// The configured login providers (ADR-0049, several since ADR-0069): the
    /// browser redirect + callback and the API/CLI exchange. Empty leaves only
    /// the credential-exchange `POST /v1/auth/login` through [`Self::auth`].
    pub oauth_providers: Vec<Arc<oauth::OAuthAuthenticator>>,
    /// Scarab's public base URL — where the outside world reaches this server.
    /// The forge-webhook callback every registered hook posts to
    /// (`{public_url}/webhooks/{forge}`, ADR-0046) is built from it, whether
    /// or not login is on. Set it with
    /// [`with_public_url`](AppState::with_public_url); the dev default only
    /// works when the forge shares this host's loopback.
    pub public_url: String,
    /// Where people open the web UI (`SCARAB_UI_URL`), when that is not
    /// [`public_url`](Self::public_url): the OAuth callback `redirect_uri`
    /// (`{ui_url}/v1/auth/callback`) and the step-up confirmation link are
    /// built from it. `None` = the public URL. Read it through
    /// [`ui_url`](AppState::ui_url).
    pub ui_url: Option<String>,
    /// What `GET /v1/about` says about this process besides its version:
    /// when it started, and the role and executor it was started with.
    pub server_facts: ServerFacts,
    /// Deployment-supplied forge-connection credentials (ADR-0060 part D): the
    /// env-override half of the one credential-resolution path. The API needs
    /// it so a connection whose credential comes from configuration is not
    /// reported as MISSING merely because it is absent from `SecretProvider`.
    /// Empty by default (every credential resolves from the secret store).
    pub credential_overrides: Arc<connections_config::CredentialOverrides>,
    /// How long a TERMINAL run's **Workspace Snapshots** are retained in the cold
    /// tier, in days (ADR-0061 s5 / ADR-0050) — the same number the GC sweeper
    /// runs on, surfaced so the API can *state the promise* instead of leaving it
    /// implicit in a sweeper's config. Defaults to the config default (14); set it
    /// from the boot config with
    /// [`with_snapshot_retention_days`](AppState::with_snapshot_retention_days)
    /// so the UI never quotes a different number than the sweeper enforces.
    pub snapshot_retention_days: u32,
    /// Step-up confirmation (ADR-0073). [`AppState::new`] leaves it
    /// [`Off`](step_up::StepUpPolicy::Off) — a hand-built state, or
    /// `SCARAB_DEV_INSECURE`; production wires
    /// [`with_step_up`](AppState::with_step_up) in `main.rs`.
    pub step_up: step_up::StepUpPolicy,
    /// The OrgSecurityEventLog, for the records an operation writes beside
    /// the step-up ones (`secret.match_checked`, and the hourly and daily
    /// limits that count them). [`with_step_up`](AppState::with_step_up) sets it to
    /// the step-up service's log; `main.rs` also wires it when login is on
    /// and step-up is not enforced. `None` (dev-insecure, a hand-built
    /// state): nothing is recorded or counted.
    pub security_events: Option<Arc<dyn scarab_identity::OrgSecurityEventLog>>,
    /// Each org's leak check limits (`/v1/orgs/{org}/security/leak-checks`).
    /// `None` (a hand-built state): every org has the defaults and the
    /// limits cannot be changed (PUT 404).
    pub leak_check_limits: Option<Arc<dyn scarab_identity::LeakCheckLimitsStore>>,
    /// Each org's Fork Run approval setting (ADR-0086 §9,
    /// `/v1/orgs/{org}/security/fork-run-approval`), which Run creation
    /// reads. `None` (a hand-built state): every org has the default,
    /// `agent_started`, and the setting cannot be changed (PUT 404).
    pub fork_run_approval: Option<Arc<dyn scarab_identity::ForkRunApprovalStore>>,
    /// The label, annotation and toleration keys a step author's
    /// `k8s_overlay` may set, from the operator's placement config
    /// (`author_overlay`). Run admission checks an overlay against them, as
    /// the k8s executor does before it creates the Pod. [`AppState::new`]
    /// leaves the shipped default; `main.rs` wires the loaded config with
    /// [`with_author_overlay`](AppState::with_author_overlay).
    pub author_overlay: scarab_executor_k8s::AuthorOverlayConfig,
    /// The operator's placement config, when this server runs the k8s
    /// executor: Run admission checks each Step's `placement_profiles`
    /// against its profile registry ([`PlacementConfig::profile_refusals`](scarab_executor_k8s::PlacementConfig::profile_refusals)).
    /// `None` (another executor, or a hand-built state): not checked.
    pub placement: Option<Arc<scarab_executor_k8s::PlacementConfig>>,
    /// The turns webhook deliveries take ([`DeliverySlots`]); the shutdown
    /// path waits for them with [`drain_webhook_deliveries`].
    delivery_slots: DeliverySlots,
}

/// How many webhook deliveries run at once (git-bug 23e3a09): each one holds
/// a permit from the moment before its id is recorded until its task ends.
pub const WEBHOOK_DELIVERY_SLOTS: u32 = 64;

/// How long a delivery waits for a permit before it is answered 503 with
/// nothing recorded: GitHub's delivery timeout.
pub const WEBHOOK_DELIVERY_SLOT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The permits webhook deliveries take ([`WEBHOOK_DELIVERY_SLOTS`]) and how
/// long one waits for a permit. Which try of a delivery runs is decided by
/// the database, on every replica (the try lease, ADR-0083 §7).
#[derive(Clone)]
struct DeliverySlots {
    permits: Arc<tokio::sync::Semaphore>,
    count: u32,
    wait: std::time::Duration,
}

impl DeliverySlots {
    fn new(count: u32, wait: std::time::Duration) -> Self {
        Self {
            permits: Arc::new(tokio::sync::Semaphore::new(count as usize)),
            count,
            wait,
        }
    }
}

/// Wait, at most `wait`, for every webhook delivery task to end, and return
/// how many were still running when the wait ended. The shutdown path calls
/// it after the HTTP server stopped: a delivery whose forge stopped waiting
/// runs in a task nothing else waits for, and its try holds the delivery
/// until it ends or its lease lapses.
pub async fn drain_webhook_deliveries(st: &AppState, wait: std::time::Duration) -> usize {
    let slots = &st.delivery_slots;
    let all = slots.permits.acquire_many(slots.count);
    match tokio::time::timeout(wait, all).await {
        Ok(_) => 0,
        Err(_) => (slots.count as usize).saturating_sub(slots.permits.available_permits()),
    }
}

impl AppState {
    pub fn new(db: Arc<dyn Db>, clock: Arc<dyn Clock>, logs: Arc<LogService>) -> Self {
        Self {
            db,
            clock,
            logs,
            github_webhook_secret: None,
            forgejo_webhook_secret: None,
            connections: None,
            forge: None,
            forge_adapters: None,
            schedules: None,
            auth: None,
            sessions: None,
            api_tokens: None,
            api_token_uses: Arc::default(),
            environment_governance: None,
            policies: None,
            libraries: None,
            library_fetcher: None,
            driver_health: None,
            org_environments: None,
            plugins: None,
            broker_plugins: None,
            delegated_calls: None,
            broker_journal_queue: plugin::broker_proxy::JOURNAL_QUEUE,
            broker_upstream_loopback_allowed: false,
            plugin_endpoint_limits: Arc::default(),
            plugin_endpoint_upstream_override: None,
            oauth: None,
            oauth_refresh_key: None,
            plugin_tokens: None,
            plugin_api_tokens: None,
            plugin_policy: Arc::new(plugin::policy::PluginPolicy::off()),
            secret_coverage: None,
            oidc: None,
            gate_token_secret: None,
            secrets: None,
            results_token_secret: None,
            artifact_store: None,
            workspace_cas: None,
            widening_cas: None,
            attacher: None,
            debug_launcher: None,
            ui_dir: None,
            rbac: None,
            identities: None,
            oauth_providers: Vec::new(),
            public_url: "http://localhost:8080".into(),
            ui_url: None,
            server_facts: ServerFacts::started_now(),
            credential_overrides: Arc::new(connections_config::CredentialOverrides::new()),
            snapshot_retention_days: DEFAULT_SNAPSHOT_RETENTION_DAYS,
            step_up: step_up::StepUpPolicy::Off,
            security_events: None,
            leak_check_limits: None,
            fork_run_approval: None,
            author_overlay: scarab_executor_k8s::AuthorOverlayConfig::default(),
            placement: None,
            delivery_slots: DeliverySlots::new(WEBHOOK_DELIVERY_SLOTS, WEBHOOK_DELIVERY_SLOT_WAIT),
        }
    }

    /// Run at most `count` webhook deliveries at once, and answer 503 to a
    /// delivery that waited `wait` for a turn. [`AppState::new`] sets
    /// [`WEBHOOK_DELIVERY_SLOTS`] and [`WEBHOOK_DELIVERY_SLOT_WAIT`].
    pub fn with_webhook_delivery_slots(mut self, count: u32, wait: std::time::Duration) -> Self {
        self.delivery_slots = DeliverySlots::new(count, wait);
        self
    }

    /// The placement config the k8s executor applies ([`AppState::placement`]):
    /// Run admission refuses a profile name its registry does not hold, and
    /// a `registry_auth_only` profile on a Step without `registry_auth`.
    pub fn with_placement(mut self, placement: scarab_executor_k8s::PlacementConfig) -> Self {
        self.placement = Some(Arc::new(placement));
        self
    }

    /// The keys a step author's `k8s_overlay` may set
    /// ([`AppState::author_overlay`]): the placement config's
    /// `author_overlay`, the same lists the k8s executor applies.
    pub fn with_author_overlay(
        mut self,
        allowed: scarab_executor_k8s::AuthorOverlayConfig,
    ) -> Self {
        self.author_overlay = allowed;
        self
    }

    /// Enforce step-up confirmation (ADR-0073): every crown-jewel route needs
    /// a passkey StepUpConfirmation, and the passkey ceremony endpoints are
    /// live.
    pub fn with_step_up(mut self, service: step_up::StepUpService) -> Self {
        self.security_events = Some(service.event_log());
        self.step_up = step_up::StepUpPolicy::Enforce(Arc::new(service));
        self
    }

    /// Record operations in `log` ([`AppState::security_events`]) when
    /// step-up is not enforced. [`with_step_up`](AppState::with_step_up)
    /// sets it already.
    pub fn with_security_events(
        mut self,
        log: Arc<dyn scarab_identity::OrgSecurityEventLog>,
    ) -> Self {
        self.security_events = Some(log);
        self
    }

    /// Keep each org's leak check limits in `store`
    /// ([`AppState::leak_check_limits`]).
    pub fn with_leak_check_limits(
        mut self,
        store: Arc<dyn scarab_identity::LeakCheckLimitsStore>,
    ) -> Self {
        self.leak_check_limits = Some(store);
        self
    }

    /// Keep each org's Fork Run approval setting in `store`
    /// ([`AppState::fork_run_approval`]).
    pub fn with_fork_run_approval(
        mut self,
        store: Arc<dyn scarab_identity::ForkRunApprovalStore>,
    ) -> Self {
        self.fork_run_approval = Some(store);
        self
    }

    /// The cold-tier Workspace-Snapshot retention window the sweeper actually
    /// enforces (ADR-0061 s5). Wire it from `config.retention_workspace_days` so
    /// what the UI promises and what GC does are one number.
    pub fn with_snapshot_retention_days(mut self, days: u32) -> Self {
        self.snapshot_retention_days = days;
        self
    }

    /// Deployment-supplied connection credentials (ADR-0060 part D): the
    /// env-override half of the one credential-resolution path, built at boot
    /// from the `connections:` block plus `SCARAB_GITHUB_APP_PEM[_FILE]`.
    pub fn with_credential_overrides(
        mut self,
        overrides: Arc<connections_config::CredentialOverrides>,
    ) -> Self {
        self.credential_overrides = overrides;
        self
    }

    /// Set the HMAC secret for external-gate release tokens (ADR-0034).
    pub fn with_gate_token_secret(mut self, secret: Vec<u8>) -> Self {
        self.gate_token_secret = Some(secret);
        self
    }

    /// Set the HMAC secret for fence-scoped step-results ingest tokens (ADR-0042).
    pub fn with_results_token_secret(mut self, secret: Vec<u8>) -> Self {
        self.results_token_secret = Some(secret);
        self
    }

    /// Enable the secrets management endpoints, backed by `secrets`.
    pub fn with_secrets(mut self, secrets: Arc<dyn scarab_secrets::SecretProvider>) -> Self {
        self.secrets = Some(secrets);
        self
    }

    /// Enable the OIDC issuer (JWKS + discovery endpoints).
    pub fn with_oidc(mut self, issuer: Arc<oidc::Rs256Issuer>) -> Self {
        self.oidc = Some(issuer);
        self
    }

    /// Govern Deploy Runs by org-level Environments (ADR-0071): eligibility
    /// and effective protection at Run creation and gate approval, and the
    /// per-repo environment reads.
    pub fn with_environment_governance(
        mut self,
        governance: Arc<dyn scarab_project::EnvironmentGovernanceStore>,
    ) -> Self {
        self.environment_governance = Some(governance);
        self
    }

    /// Consult stored Policies at Run creation (ADR-0075).
    pub fn with_policies(mut self, policies: Arc<dyn scarab_policy::store::PolicyStore>) -> Self {
        self.policies = Some(policies);
        self
    }

    /// Resolve `lib:` targets and refuse yanked versions (ADR-0076).
    pub fn with_libraries(
        mut self,
        libraries: Arc<dyn scarab_policy::library::LibraryStore>,
    ) -> Self {
        self.libraries = Some(libraries);
        self
    }

    /// Report the converged driver's health on `/livez` (git-bug afa9f07).
    pub fn with_driver_health(mut self, health: Arc<converged::DriverHealth>) -> Self {
        self.driver_health = Some(health);
        self
    }

    /// Fetch libraries from public forges (ADR-0076 §4).
    pub fn with_library_fetcher(
        mut self,
        fetcher: Arc<dyn library_fetch::AnonymousFetcher>,
    ) -> Self {
        self.library_fetcher = Some(fetcher);
        self
    }

    /// The stores Run admission reads ([`AdmissionPorts`]).
    pub fn admission_ports(&self) -> AdmissionPorts<'_> {
        AdmissionPorts {
            governance: self.environment_governance.as_deref(),
            policies: self.policies.as_deref(),
            libraries: self.libraries.as_deref(),
            plugins: self.plugins.as_deref(),
            links: self.actor_links(),
            connections: self.connections.as_deref(),
            author_overlay: Some(&self.author_overlay),
            placement: self.placement.as_deref(),
            fork_run_approval: self.fork_run_approval.as_deref(),
        }
    }

    /// The stores that link a webhook actor to a Principal ([`ActorLinks`]).
    pub(crate) fn actor_links(&self) -> ActorLinks<'_> {
        ActorLinks {
            connections: self.connections.as_deref(),
            identities: self.identities.as_deref(),
            providers: &self.oauth_providers,
        }
    }

    /// Enable the org-level Environment endpoints (ADR-0071).
    pub fn with_org_environments(
        mut self,
        org_environments: Arc<dyn scarab_project::OrgEnvironmentStore>,
    ) -> Self {
        self.org_environments = Some(org_environments);
        self
    }

    /// Enable the plugin registry and its endpoints (ADR-0072) under
    /// `policy`.
    pub fn with_plugins(
        mut self,
        plugins: Arc<dyn scarab_plugin::PluginStore>,
        policy: plugin::policy::PluginPolicy,
    ) -> Self {
        self.plugins = Some(plugins);
        self.plugin_policy = Arc::new(policy);
        self
    }

    /// Serve the broker from `store` — the registry on the broker's own
    /// small pool — instead of [`Self::with_plugins`]'s.
    pub fn with_broker_plugin_store(mut self, store: Arc<dyn scarab_plugin::PluginStore>) -> Self {
        self.broker_plugins = Some(store);
        self
    }

    /// Turn the OAuth authorization server on (ADR-0086 §7): its records in
    /// `store`, refresh secrets derived with `refresh_key`.
    pub fn with_oauth_server(
        mut self,
        store: Arc<dyn scarab_identity::OAuthStore>,
        refresh_key: Vec<u8>,
    ) -> Self {
        self.oauth = Some(store);
        self.oauth_refresh_key = Some(Arc::new(refresh_key));
        self
    }

    /// Reach every installation's endpoint at `base` instead of its Service:
    /// for a test whose fake Plugin listens on the host. Never set by
    /// configuration.
    pub fn with_plugin_endpoint_upstream(mut self, base: impl Into<String>) -> Self {
        self.plugin_endpoint_upstream_override = Some(base.into());
        self
    }

    /// Serve PluginApi's handles and journal from `store` (ADR-0086 §4).
    pub fn with_delegated_calls(
        mut self,
        store: Arc<dyn scarab_plugin::DelegatedCallStore>,
    ) -> Self {
        self.delegated_calls = Some(store);
        self
    }

    /// Size the CredentialBroker's journal queue (default
    /// [`plugin::broker_proxy::JOURNAL_QUEUE`]). A test makes it small to reach
    /// "journal full" without thousands of requests.
    pub fn with_broker_journal_queue(mut self, entries: usize) -> Self {
        self.broker_journal_queue = entries;
        self
    }

    /// Let the read proxy connect to loopback addresses (default: refused).
    /// For a test whose fake upstream listens on 127.0.0.1; never set by
    /// configuration.
    pub fn with_broker_upstream_loopback_allowed(mut self, allowed: bool) -> Self {
        self.broker_upstream_loopback_allowed = allowed;
        self
    }

    /// Set how broker callers are verified (ADR-0072 §11).
    pub fn with_plugin_tokens(
        mut self,
        verifier: Arc<dyn scarab_plugin::PluginTokenVerifier>,
    ) -> Self {
        self.plugin_tokens = Some(verifier);
        self
    }

    /// Set how plugins calling the gate API are verified (ADR-0076 §7).
    pub fn with_plugin_api_tokens(
        mut self,
        verifier: Arc<dyn scarab_plugin::PluginTokenVerifier>,
    ) -> Self {
        self.plugin_api_tokens = Some(verifier);
        self
    }

    /// Enable "intentionally unset" coverage annotations (ADR-0037 D).
    pub fn with_secret_coverage(
        mut self,
        store: Arc<dyn scarab_project::SecretCoverageStore>,
    ) -> Self {
        self.secret_coverage = Some(store);
        self
    }

    /// Set the GitHub webhook HMAC secret (from `SCARAB_GITHUB_WEBHOOK_SECRET`).
    pub fn with_github_webhook_secret(mut self, secret: Vec<u8>) -> Self {
        self.github_webhook_secret = Some(secret);
        self
    }

    /// Set the Forgejo webhook HMAC secret (from `SCARAB_FORGEJO_WEBHOOK_SECRET`).
    pub fn with_forgejo_webhook_secret(mut self, secret: Vec<u8>) -> Self {
        self.forgejo_webhook_secret = Some(secret);
        self
    }

    /// Enable the ForgeConnection registry (dedup, resolution, auto-registration).
    pub fn with_forge_connections(
        mut self,
        connections: Arc<dyn scarab_forge::ForgeConnectionStore>,
    ) -> Self {
        self.connections = Some(connections);
        self
    }

    /// Set the forge port used to read in-repo config on a trigger.
    pub fn with_forge(mut self, forge: Arc<dyn scarab_forge::ForgePort>) -> Self {
        self.forge = Some(forge);
        self
    }

    /// Set the cron schedule index (git-bug 5d5fc8a).
    pub fn with_schedules(mut self, schedules: Arc<dyn scarab_engine::ScheduleStore>) -> Self {
        self.schedules = Some(schedules);
        self
    }

    /// Set the connection-scoped adapter factory (ADR-0060) used by the
    /// onboarding endpoints — repo enumeration and webhook registration on a
    /// connection that has no bindings yet.
    pub fn with_forge_adapters(mut self, adapters: Arc<dyn scarab_forge::ForgeAdapters>) -> Self {
        self.forge_adapters = Some(adapters);
        self
    }

    /// Enable login + session-based API authz.
    pub fn with_auth(
        mut self,
        auth: Arc<dyn scarab_identity::Authenticator>,
        sessions: Arc<dyn scarab_identity::SessionStore>,
    ) -> Self {
        self.auth = Some(auth);
        self.sessions = Some(sessions);
        self
    }

    /// Enable issued API tokens (ADR-0049 amendment): the mint/list/revoke
    /// endpoints, and `scarab_pat_…` as a bearer credential. Separate from
    /// [`with_auth`](AppState::with_auth) because a deployment may want browser
    /// login without ever issuing a machine credential.
    pub fn with_api_tokens(mut self, tokens: Arc<dyn scarab_identity::ApiTokenStore>) -> Self {
        self.api_tokens = Some(tokens);
        self
    }

    /// Serve the built web UI from `dir` (ADR-0054): `/` + SPA fallback.
    pub fn with_ui_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.ui_dir = Some(dir.into());
        self
    }

    /// Enable the artifact endpoints (ADR-0052), serving blobs from `store`.
    pub fn with_artifact_store(mut self, store: Arc<dyn scarab_storage::ObjectStore>) -> Self {
        self.artifact_store = Some(store);
        self
    }

    /// Enable the read-only workspace browser, backed by the workspace CAS
    /// (ADR-0029). Serves a step's output snapshot tree + file bytes.
    pub fn with_workspace_cas(mut self, cas: Arc<dyn scarab_storage::Cas>) -> Self {
        self.workspace_cas = Some(cas);
        self
    }

    /// Give the rerun-widening oracle its own `Cas` handle — one whose warm-leg
    /// errors PROPAGATE instead of falling through to cold (git-bug 4afaa3e
    /// amendment F1: a Depot outage must never be laundered into "expired").
    /// Without this the oracle answers over `workspace_cas`.
    pub fn with_widening_cas(mut self, cas: Arc<dyn scarab_storage::Cas>) -> Self {
        self.widening_cas = Some(cas);
        self
    }

    /// Enable the debug-shell attach endpoint, backed by an executor that can
    /// exec into a running step's Pod (the k8s executor).
    pub fn with_attacher(mut self, attacher: Arc<dyn scarab_executor_k8s::StepAttacher>) -> Self {
        self.attacher = Some(attacher);
        self
    }

    /// Enable the debug-pod endpoint, backed by an executor that can reproduce a
    /// finished step in an ephemeral Pod (the k8s executor).
    pub fn with_debug_launcher(
        mut self,
        launcher: Arc<dyn scarab_executor_k8s::DebugLauncher>,
    ) -> Self {
        self.debug_launcher = Some(launcher);
        self
    }

    /// Enable scoped RBAC (ADR-0049 C2): authorize() consults these bindings
    /// per request against the path's Org/Project scope.
    pub fn with_rbac(mut self, rbac: Arc<dyn scarab_identity::RbacStore>) -> Self {
        self.rbac = Some(rbac);
        self
    }

    /// Resolve admin-typed subjects against the Principal store (ADR-0069 §3)
    /// and serve the principals typeahead.
    pub fn with_identities(mut self, store: Arc<dyn scarab_identity::IdentityStore>) -> Self {
        self.identities = Some(store);
        self
    }

    /// The Principals `refs` (ids or handles, mixed) name, looked up once
    /// (ADR-0080 §3).
    pub(crate) async fn people<'a>(
        &self,
        refs: impl IntoIterator<Item = &'a str>,
    ) -> people::People {
        people::People::lookup(self.identities.as_deref(), refs).await
    }

    /// Set Scarab's public base URL (`SCARAB_PUBLIC_URL`) — the one place the
    /// server learns how the outside world reaches it.
    ///
    /// Deliberately **independent of authn**: it used to ride along on
    /// [`with_oauth_login`](AppState::with_oauth_login), so a deployment with
    /// login off silently kept the `http://localhost:8080` dev default and every
    /// webhook it registered was dead on arrival — the forge accepted the
    /// registration and then delivered to its own loopback. Wire this
    /// unconditionally.
    pub fn with_public_url(mut self, public_url: impl Into<String>) -> Self {
        self.public_url = public_url.into();
        self
    }

    /// Where people open the web UI, when that is not the public URL (a
    /// staging stack whose public hostname serves only `/webhooks/`). The
    /// OAuth callback and the step-up confirmation link use it; webhook
    /// URLs and forge status links stay on the public URL.
    /// The role and executor this process was started with, for `GET /v1/about`.
    pub fn with_server_facts(
        mut self,
        role: impl Into<String>,
        executor: impl Into<String>,
    ) -> Self {
        self.server_facts.role = Some(role.into());
        self.server_facts.executor = Some(executor.into());
        self
    }

    pub fn with_ui_url(mut self, ui_url: impl Into<String>) -> Self {
        self.ui_url = Some(ui_url.into());
        self
    }

    /// The UI's base URL without a trailing slash: [`ui_url`](Self::ui_url)
    /// when set, else the public URL.
    pub fn ui_url(&self) -> &str {
        self.ui_url
            .as_deref()
            .unwrap_or(&self.public_url)
            .trim_end_matches('/')
    }

    /// Enable the browser OAuth login flow (ADR-0049): `GET /v1/auth/login`
    /// redirects to the provider; the callback lands on
    /// `{ui_url}/v1/auth/callback` (see [`ui_url`](AppState::ui_url)).
    ///
    /// Auth only — the public URL comes from
    /// [`with_public_url`](AppState::with_public_url), because webhook
    /// registration needs it whether or not login is configured.
    ///
    /// Call once per provider (ADR-0069); they share the one callback URL, the
    /// state cookie naming which provider the flow went to.
    pub fn with_oauth_login(mut self, login: Arc<oauth::OAuthAuthenticator>) -> Self {
        self.oauth_providers.push(login);
        self
    }

    /// The provider a login names, or the default when it names none
    /// (ADR-0069 §4): the only provider, else the `unqualified_ids` one. With
    /// several and no default, the caller must choose — guessing would sign
    /// someone into the wrong identity. `Ok(None)` = no OAuth provider at all.
    fn oauth_provider(
        &self,
        id: Option<&str>,
    ) -> Result<Option<&Arc<oauth::OAuthAuthenticator>>, ApiError> {
        if self.oauth_providers.is_empty() {
            return Ok(None);
        }
        match id.filter(|i| !i.is_empty()) {
            Some(id) => self
                .oauth_providers
                .iter()
                .find(|p| p.provider_id() == id)
                .map(Some)
                .ok_or_else(|| ApiError::BadRequest(format!("unknown login provider `{id}`"))),
            None if self.oauth_providers.len() == 1 => Ok(self.oauth_providers.first()),
            None => self
                .oauth_providers
                .iter()
                .find(|p| p.unqualified_ids())
                .map(Some)
                .ok_or_else(|| {
                    ApiError::BadRequest(
                        "several login providers are configured — name one with `provider`".into(),
                    )
                }),
        }
    }

    /// The login provider `subject` signs in again through (git-bug 584bd03),
    /// `None` when there is no OAuth provider or none can be told.
    ///
    /// A fresh login must be THIS Principal's: an unnamed login answers 400
    /// with several providers and no default, and with a default it would
    /// send a non-default user through the default provider — signing them
    /// in as someone else. So, among the configured providers:
    /// 1. the providers the identity store has pinned to `subject` — the one
    ///    its id is prefixed with if it is among them, else the first;
    /// 2. without a store (or a pinned configured one): the id's
    ///    `provider:` prefix (ADR-0069 §2 mints `provider:handle`);
    /// 3. else the default — a bare id is the `unqualified_ids` provider's.
    pub async fn login_provider_for(&self, subject: &str) -> Option<String> {
        let configured = |id: &str| self.oauth_providers.iter().any(|p| p.provider_id() == id);
        // The prefix is the handle's (ADR-0080): an id carries none.
        let handle = self.people([subject]).await.handle(subject);
        let prefix = handle
            .split_once(':')
            .map(|(p, _)| p)
            .filter(|p| configured(p));
        if let Some(store) = self.identities.as_ref() {
            // A store error falls through to the id's spelling: this only
            // picks where the login goes, never who it signs in as.
            let pinned: Vec<String> = store
                .identities_of(subject)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|i| i.provider)
                .filter(|p| configured(p))
                .collect();
            if let Some(p) = prefix.filter(|p| pinned.iter().any(|q| q == p)) {
                return Some(p.to_string());
            }
            if let Some(p) = pinned.into_iter().next() {
                return Some(p);
            }
        }
        if let Some(p) = prefix {
            return Some(p.to_string());
        }
        self.oauth_provider(None)
            .ok()
            .flatten()
            .map(|p| p.provider_id().to_string())
    }

    /// The `fresh_login_required` refusal's `login_url` for `subject`:
    /// [`FRESH_LOGIN_URL`] naming the provider it signs in with.
    pub async fn fresh_login_url(&self, subject: &str) -> String {
        match self.login_provider_for(subject).await {
            Some(p) => format!("{FRESH_LOGIN_URL}&provider={}", oauth::percent_encode(&p)),
            None => FRESH_LOGIN_URL.to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// DTOs — the IR subset (ADR-0009). These carry the OpenAPI schema; the pure
// `scarab-pipeline` IR types cannot derive `ToSchema` (that would pull infra
// into a pure crate), so the server mirrors the subset and converts.
// ---------------------------------------------------------------------------

/// `POST /v1/runs` body: an inline pipeline to run immediately, plus any launch
/// parameters declared by the pipeline's `interface`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateRunRequest {
    pub pipeline: PipelineDto,
    /// Supplied launch parameters, `name → value`. Resolved against
    /// `pipeline.interface.inputs` at creation: coerced to the declared types,
    /// defaults applied, validated fail-closed. Absent = none supplied.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub params: std::collections::BTreeMap<String, serde_json::Value>,
    /// Optional caller-supplied **reason** for this inline run,
    /// stamped as the run **Headline** (`trigger_title`) for this `api`-style
    /// dispatch. Accepted and stamped verbatim, no requiredness check. Absent =
    /// no headline.
    #[serde(default)]
    pub reason: Option<String>,
}

/// The inline pipeline (IR subset).
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct PipelineDto {
    /// IR schema version.
    pub ir_version: u32,
    /// The pipeline's launch/reuse interface — its declared
    /// typed parameters (`inputs`) and exposed outputs. Carried as the pure
    /// `scarab_pipeline::Interface` (opaque object in the schema; the pure crate
    /// cannot derive `ToSchema`). Absent = no parameters.
    #[serde(default, skip_serializing_if = "scarab_pipeline::Interface::is_empty")]
    #[schema(value_type = Object)]
    pub interface: scarab_pipeline::Interface,
    /// Opt-in run budget in seconds: the run fails once its
    /// **active** time (gate-suspended time excluded) exceeds this. No default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<u32>,
    pub steps: Vec<StepDto>,
}

/// One step (IR subset): the step contract is an OCI `image` + `command`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct StepDto {
    pub id: String,
    pub image: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Secret keys to resolve and inject at launch.
    #[serde(default)]
    pub secrets: Vec<String>,
    #[serde(default)]
    pub needs: Vec<String>,
    /// Explicit input workspaces: the subset of `needs` whose output
    /// workspace this step consumes. Absent = implicit-by-default (inherit every
    /// need's workspace). Naming a subset both restricts what flows in and
    /// sharpens restart invalidation — the skip-if-unchanged signature is then
    /// computed over exactly these inputs (mirrors `scarab_pipeline::StepSpec`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Vec<String>>,
    /// Explicit output workspace paths: the workspace-relative paths
    /// this step publishes downstream. Absent = the whole workspace. A declared
    /// path the step did not produce fails the step (fail-closed), so this is a
    /// contract, not a filter (mirrors `scarab_pipeline::StepSpec`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Vec<String>>,
    /// Privilege escalation requested above the hardened baseline.
    /// On an inline API run only the self-service `run_as_root` grant is admitted
    /// (it stays inside the sandbox); governed grants (add-capabilities /
    /// privileged) require a target Environment and are rejected fail-closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Object)]
    pub security: Option<scarab_pipeline::StepSecurity>,
    /// Opt-in retry policy `{on, max}`. ⚠ At-least-once: retry
    /// re-runs the whole step at-least-once; enable only if the step is
    /// idempotent or fenced against a cooperating sink. Never-started infra
    /// failures auto-retry regardless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Object)]
    pub retry: Option<scarab_pipeline::Retry>,
    /// Per-step execution deadline in seconds. Absent = the global
    /// default (1h). Exceeding it is a `Timeout` failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u32>,
    /// PlacementProfile names this step runs on; their admin-defined
    /// k8s overlays merge onto the Pod in listed order. Empty = the default profile.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placement_profiles: Vec<String>,
    /// Requested compute resources: exact `cpu_millis`/`memory_mib`.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub resources: scarab_pipeline::Resources,
    /// Governed raw pod-spec overlay. Carries no authority; an inline
    /// API run targets no Environment, so any overlay is rejected fail-closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Object)]
    pub k8s_overlay: Option<serde_json::Value>,
    /// Sidecar services: throwaway backing containers co-located in
    /// this step's Pod, reachable at `localhost:<port>`, with an optional
    /// readiness probe gating the step's main container start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Object)]
    pub services: Vec<scarab_pipeline::ServiceSpec>,
    /// Shared-service opt-in: names of pipeline-level shared services
    /// this step reaches over the network (DNS `<name>:<port>` + readiness gate).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
    /// NOT part of the inline IR subset: read only so [`create_run`] can
    /// refuse the field ADR-0074 removed with the Deployment record, naming
    /// its replacement, instead of silently dropping it. Never serialized
    /// into the stored IR; not in the schema.
    #[serde(default, skip_serializing)]
    #[schema(ignore)]
    pub deployment_requests: Option<serde_json::Value>,
    /// NOT part of the inline IR subset: read only so [`create_run`] can
    /// refuse a `gate: deployment` step (removed by ADR-0074). Never
    /// serialized; not in the schema.
    #[serde(default, skip_serializing)]
    #[schema(ignore)]
    pub gate: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CreateRunResponse {
    pub id: String,
    pub status: String,
}

/// `POST /v1/repos/{org}/{repo}/dispatch` body: dispatch a **named** pipeline at
/// a `ref`, supplying its declared launch parameters. Unlike
/// the inline `POST /v1/runs` escape hatch, this rides the read-at-ref → compile
/// → admission machinery — a dispatched deploy hits Environment governance.
#[derive(Debug, Deserialize, ToSchema)]
pub struct DispatchRequest {
    /// The ref to dispatch at (branch/tag/sha). Resolved to a concrete commit;
    /// the run pins to that commit.
    pub r#ref: String,
    /// The pipeline to run — a `.scarab` name (e.g. `deploy`) or a full
    /// `.scarab/*.yaml` path.
    pub pipeline: String,
    /// Supplied launch parameters, `name → value`. Resolved against
    /// the pipeline's `interface.inputs` at the resolved commit: coerced,
    /// defaulted, validated fail-closed. Absent = none supplied.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub params: std::collections::BTreeMap<String, serde_json::Value>,
    /// Which trigger to dispatch: `manual` (default) or `api`. The pipeline must
    /// declare the matching `on:`.
    #[serde(default)]
    pub kind: DispatchKind,
    /// Optional operator-supplied **reason** for this dispatch,
    /// stamped as the run **Headline** (`trigger_title`). The endpoint accepts and
    /// stamps it verbatim — it performs **no** requiredness check; requiredness is
    /// an Environment `ProtectionRule` enforced at admission (thread D). Absent =
    /// no headline.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Query for the manual-dispatch catalog + interface describe endpoints
/// (ADR-0043 §4): the ref to read the config at. Resolved to a concrete commit
/// SHA, which is echoed back so the form and the eventual dispatch see
/// byte-identical config. Absent = `HEAD`.
#[derive(Debug, Deserialize)]
pub struct PipelineRefQuery {
    #[serde(default = "default_pipeline_ref")]
    pub r#ref: String,
}

fn default_pipeline_ref() -> String {
    "HEAD".to_string()
}

/// `GET /v1/repos/{org}/{repo}/pipelines?ref=` body: the manually-dispatchable
/// catalog at a ref. Lightweight — each entry is an `on:`-only
/// read, not a full compile. `sha` is the ref resolved to a concrete commit.
#[derive(Debug, Serialize, ToSchema)]
pub struct PipelineCatalogResponse {
    /// The ref resolved to a concrete commit — the catalog reflects this exact
    /// commit, and a subsequent describe/dispatch should pin to it.
    pub sha: String,
    /// Every `.scarab/*.{yaml,yml}` at the commit (excluding `.scarab/lib/**`
    /// and files marked `kind: library`), path-sorted.
    pub pipelines: Vec<CatalogEntry>,
}

/// One pipeline in the dispatch catalog: its selection `name` and whether it
/// opts into `manual` / `api` dispatch (its `on:` includes that trigger).
#[derive(Debug, Serialize, ToSchema)]
pub struct CatalogEntry {
    /// The bare selection name (e.g. `deploy`) — what a describe/dispatch call
    /// passes as `pipeline`.
    pub name: String,
    /// This pipeline declares `on: manual` — it appears in the human catalog.
    pub manual: bool,
    /// This pipeline declares `on: api` — its programmatic dispatch sibling.
    pub api: bool,
    /// Set when this single file failed to parse — the rest of the catalog still
    /// lists (a broken sibling does not fail the whole listing).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Query for the ref picker (ADR-0046): an optional case-insensitive substring
/// the ref name must contain. Absent/blank returns every branch and tag.
#[derive(Debug, Deserialize)]
pub struct RefsQuery {
    #[serde(default)]
    pub q: Option<String>,
}

/// `GET /v1/repos/{org}/{repo}/refs?q=` body: the repo's branches and tags for a
/// searchable ref picker. Scoped to branches + tags — recent commits
/// and open-PR head-refs are a deliberate follow-up, not part of v1.
#[derive(Debug, Serialize, ToSchema)]
pub struct RefsResponse {
    /// Branches first, then tags; each group name-sorted.
    pub refs: Vec<RefDto>,
    /// The repo's default branch (`main`, `master`, …), which the picker
    /// starts on. Absent when the forge could not say; the picker then reads
    /// the catalog at `HEAD`.
    pub default_branch: Option<String>,
}

/// One branch or tag: its kind, bare name, and the short SHA of the commit it
/// points at (a resolved-SHA hint for the picker row). The full SHA is
/// intentionally omitted — selecting a ref re-resolves it through the pipelines
/// endpoint, which is the authority on the pinned commit.
#[derive(Debug, Serialize, ToSchema)]
pub struct RefDto {
    /// `branch` or `tag`.
    pub kind: String,
    /// The bare ref name (no `refs/{heads,tags}/` prefix), e.g. `main`, `v0.3.1`.
    pub name: String,
    /// The 7-char short SHA of the commit the ref points at.
    pub short_sha: String,
}

/// `GET /v1/repos/{org}/{repo}/pipelines/{name}/interface?ref=` body: the
/// compiled, typed launch-parameter schema for ONE selected pipeline. A pure function of the compiled IR — the same compile path dispatch
/// rides — so the form and the run validate against byte-identical specs.
#[derive(Debug, Serialize, ToSchema)]
pub struct PipelineInterfaceResponse {
    /// The ref resolved to a concrete commit — the interface reflects this exact
    /// commit; a subsequent dispatch should pin to it.
    pub sha: String,
    /// This pipeline opts into `manual` dispatch (`on: manual`).
    pub manual: bool,
    /// This pipeline opts into `api` dispatch (`on: api`).
    pub api: bool,
    /// The declared typed launch parameters (name, type, required, default,
    /// options, validate, description) — the compiled `interface.inputs`.
    #[schema(value_type = Vec<Object>)]
    pub inputs: Vec<scarab_pipeline::ParamSpec>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RunStatusResponse {
    pub id: String,
    pub status: String,
    /// The **run number** — the per-repo sequential `#N`,
    /// the human handle shown in the run-detail breadcrumb + gutter. Absent for
    /// untenanted inline runs and pre-allocation runs. Distinct from `id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_number: Option<i64>,
    pub steps: Vec<StepStatusDto>,
    /// The run's frozen launch parameters, `name → typed value`.
    /// A run-level constant resolved once at creation; non-secret by contract,
    /// so safe to expose. Empty when the run took none. Lets the UI's
    /// re-run flow pre-fill the form from the prior run's params.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[schema(value_type = Object)]
    pub params: std::collections::BTreeMap<String, serde_json::Value>,
    /// The pipeline this run executed (the bare `.scarab/<name>` selection).
    /// Absent for inline runs and runs created before pipeline-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
    /// The run **Headline** — the one human line saying what this run
    /// is about (a push's commit subject; later a PR title / dispatch reason),
    /// disambiguated by the trigger kind. Display/audit only; absent when the
    /// trigger carried no headline and on runs created before headline-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_title: Option<String>,
    /// The PR **base** branch — the branch a `pull_request` run
    /// targets, rendered `base ← head` in the ref cluster. A discrete origin
    /// fact; absent for non-PR runs and runs created before base-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_pr_base: Option<String>,
    /// The PR **head** branch — the branch a `pull_request` run comes from
    /// (`pull_request.head.ref`, without `refs/heads/`), as the forge sent
    /// it: a fork PR's is the fork's branch name. The run's `git_ref` is
    /// `refs/pull/<N>/head`, which does not name it. Absent for non-PR runs
    /// and runs created before head-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_pr_head: Option<String>,
    /// This run's **Workspace Snapshot** retention promise — the
    /// cold tier's time bound, made explicit rather than left implicit in a
    /// sweeper's config, plus any manual pin over it.
    pub snapshot_retention: SnapshotRetentionDto,
    /// The library versions this Run uses that are yanked in its org now.
    /// A Rerun or Retry of a Step from one is refused at
    /// launch: it reuses the Steps the Run was compiled with. Empty when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub yanked_libraries: Vec<run_origin::RunYankDto>,
    /// The Environment the Run names (its pipeline's `environment:`), with
    /// its display name. Absent for a Run that names none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<run_origin::RunEnvironmentDto>,
}

/// The cold-tier retention promise over one Run's **Workspace Snapshots**.
///
/// Workspace Snapshots have two tiers with two policies. The warm
/// workspace service is bounded by **space** (LRU) and promises nothing — a miss
/// there is slower, never wrong. Object storage is the cold tier, bounded by
/// **time**, and *that* is the guarantee a user is given. Everything in this DTO
/// describes the cold tier only; nothing here can or should say anything about
/// the warm tier.
#[derive(Debug, Serialize, ToSchema)]
pub struct SnapshotRetentionDto {
    /// The retention window in days — what the GC sweeper actually enforces.
    pub retention_days: u32,
    /// When this run's Workspace Snapshots stop being promised (epoch millis).
    /// `None` while the run is **non-terminal**: a run that has not settled —
    /// including one suspended on a gate for weeks — is never GC-eligible
    /// regardless of age, so no expiry applies yet. Also `None` while
    /// **pinned**, because a pin holds the window open indefinitely.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// The promise has **lapsed**: this run is terminal, unpinned, and past its
    /// window, so its snapshots may already have been swept. Not the same as
    /// "gone" — GC is periodic and content is shared, so data often outlives the
    /// promise. The honest word for it is *expired*, not *deleted*, and a rerun
    /// resolves the difference by checking the store.
    pub expired: bool,
    /// A human **pinned** this run's Workspace Snapshots — hold them past the
    /// window for an investigation.
    pub pinned: bool,
    /// Who pinned it (`None` when unpinned, or when auth is off).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_by: Option<String>,
    /// When it was pinned, epoch millis.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_at: Option<i64>,
}

impl people::ShowsPeople for SnapshotRetentionDto {
    fn refs(&self) -> Vec<&str> {
        self.pinned_by.as_deref().into_iter().collect()
    }
    fn show(&mut self, people: &people::People) {
        if let Some(by) = &mut self.pinned_by {
            people.show_one(by);
        }
    }
}

/// Build the retention promise for a run from its durable facts plus the
/// deployment's window. Pure, so the UI copy and the sweeper's behaviour cannot
/// drift apart by arithmetic.
fn snapshot_retention_dto(
    r: &scarab_engine::SnapshotRetention,
    retention_days: u32,
    now: Timestamp,
) -> SnapshotRetentionDto {
    let pinned = r.pinned_at.is_some();
    let window_ms = (retention_days as i64) * 24 * 60 * 60 * 1000;
    // Only a settled, unpinned run is on the clock at all.
    let expires_at = (!pinned && r.terminal).then(|| r.settled_at.0 + window_ms);
    SnapshotRetentionDto {
        retention_days,
        expires_at,
        expired: expires_at.is_some_and(|e| now.0 >= e),
        pinned,
        pinned_by: r.pinned_by.clone(),
        pinned_at: r.pinned_at.map(|t| t.0),
    }
}

/// `GET /v1/runs` body: the most recent runs, newest first.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunListResponse {
    pub runs: Vec<RunSummaryDto>,
}

/// One run in the list view: identity, status, creation time (epoch millis),
/// and — when the run was stamped at creation — its owning tenant.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunSummaryDto {
    pub id: String,
    pub status: String,
    pub created_at: i64,
    /// Run duration in millis: `updated_at - created_at`. For a terminal run
    /// this is its total wall time; for an in-flight run, elapsed-to-last-update.
    /// Drives the dashboard's per-run bar heights.
    pub duration_ms: i64,
    /// The owning org, if the run is tenanted (trigger-created).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    /// The owning project (repo name), if tenanted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The **run number** — the per-repo sequential `#N`,
    /// the human handle shown in the run-list gutter. Absent for untenanted
    /// inline runs and runs created before run-number allocation. Distinct from
    /// the opaque, unguessable `id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_number: Option<i64>,
    /// The run's **origin** — the trigger facts it was born from, each stamped at
    /// creation and independently nullable (sparse across trigger kinds; all
    /// absent on runs created before origin-stamping). The trigger kind
    /// (`push`/`pull_request`/`tag`/…).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_kind: Option<String>,
    /// The **Actor** login — who caused the trigger (UI labels it "author").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// The symbolic branch/tag ref the run ran on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// The resolved commit the run pinned to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    /// The pull-request number, for `pull_request` runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    /// The PR **base** branch — the branch a `pull_request` run
    /// targets, rendered `base ← head` in the ref cluster. A discrete origin
    /// fact; absent for non-PR runs and runs created before base-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_pr_base: Option<String>,
    /// The PR **head** branch — the branch a `pull_request` run comes from
    /// (`pull_request.head.ref`, without `refs/heads/`), as the forge sent
    /// it: a fork PR's is the fork's branch name. The run's `git_ref` is
    /// `refs/pull/<N>/head`, which does not name it. Absent for non-PR runs
    /// and runs created before head-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_pr_head: Option<String>,
    /// The pipeline this run executed (the bare `.scarab/<name>` selection).
    /// Absent for inline runs and runs created before pipeline-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
    /// The run **Headline** — the one human line saying what this run
    /// is about (a push's commit subject; later a PR title / dispatch reason),
    /// disambiguated by the trigger kind. Display/audit only; absent when the
    /// trigger carried no headline and on runs created before headline-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_title: Option<String>,
    /// The Environment this run deploys into — present only for a
    /// deploy run, whose pipeline declared `environment:`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// Whether this is a **deploy Run**: its pipeline, or one of
    /// its Steps, is marked `deploy: true`. Independent of `environment`.
    pub deploy: bool,
    /// The run's **waiting gates** (git-bug `c489346`): gate steps that are
    /// `Pending`, reached (every need `Succeeded`) and have an open Attempt —
    /// the engine's "waiting gate". Since a waiting gate holds only its
    /// dependents, a Run with one can still be `running` while
    /// independent steps run, so this — not `status == suspended` — is what
    /// says a Run waits on a gate. Omitted when empty (and always for a
    /// terminal or queued Run).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_gates: Vec<WaitingGateDto>,
    /// For a `cancelled` Run, the newer Run whose start cancelled it: a newer
    /// Run of the same pipeline on the same ref or pull request, or a newer
    /// Run in a `cancel-in-progress` concurrency group. Absent for any other
    /// status, for a Run a person cancelled, and for Runs cancelled before
    /// this was recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<String>,
    /// For a `failed` or `dead_lettered` Run, the id of the step that failed
    /// first. Absent for any other status, and for a dead-lettered Run that
    /// failed no step (the engine gave up on the Run, not on a step).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_step: Option<String>,
    /// For a `failed` or `dead_lettered` Run, how many of its steps failed,
    /// `failed_step` included. Absent when `failed_step` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_steps_count: Option<u32>,
    /// For a `suspended` Run, the gate it is held at: of its waiting gates,
    /// the one whose wait opened first. A Run is suspended only on gates, so
    /// this is absent only for a Run that is not suspended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<WaitingForDto>,
}

/// The gate a suspended Run is held at ([`RunSummaryDto::waiting_for`]).
#[derive(Debug, Serialize, ToSchema)]
pub struct WaitingForDto {
    /// The gate step's id.
    pub step: String,
    /// `manual` (an approval anyone with write access gives),
    /// `environment_approval` (a `manual` gate the Environment's approvers
    /// release), `timer`, `external` or `plugin`.
    pub kind: String,
}

/// One waiting gate of a run in the list view ([`RunSummaryDto::waiting_gates`]).
#[derive(Debug, Serialize, ToSchema)]
pub struct WaitingGateDto {
    /// The gate step's id.
    pub step: String,
    /// The gate step's key: how a step route's `{step}` names it.
    pub key: String,
    /// The gate kind: `manual` / `timer` / `external`.
    pub kind: String,
    /// When its wait opened (epoch millis): its open Attempt's start.
    pub since: i64,
}

/// The list view's runs, each with its waiting gates. Steps are read only for
/// a `Running` or `Suspended` run — the only ones that can have a waiting gate.
async fn run_summaries(
    st: &AppState,
    runs: Vec<scarab_engine::RunSummary>,
) -> Result<Vec<RunSummaryDto>, ApiError> {
    // Only an active run can wait on a gate. Their steps are read in ONE
    // batched query for the page (review fit-F8): the list endpoints are
    // polled, and one `steps_of_run` per active run grew with the page.
    let active: Vec<RunId> = runs
        .iter()
        .filter(|r| matches!(r.status, RunStatus::Running | RunStatus::Suspended))
        .map(|r| r.run.clone())
        .collect();
    let mut steps_by_run = if active.is_empty() {
        std::collections::HashMap::new()
    } else {
        st.db.steps_of_runs(&active).await?
    };
    let mut out = Vec::with_capacity(runs.len());
    for r in runs {
        let active = matches!(r.status, RunStatus::Running | RunStatus::Suspended);
        let suspended = r.status == RunStatus::Suspended;
        let run = r.run.clone();
        let approval_gates = r.environment_approval_gates.clone();
        let mut dto = RunSummaryDto::from(r);
        if active {
            let steps = steps_by_run.remove(&run).unwrap_or_default();
            dto.waiting_gates = run_gate_view::waiting_gates(&steps)
                .into_iter()
                .filter_map(|s| {
                    Some(WaitingGateDto {
                        step: s.step.0.clone(),
                        key: s.key.clone().unwrap_or_else(|| s.step.0.clone()),
                        kind: s.gate_kind.clone()?,
                        since: s.attempts.last()?.started_at.0,
                    })
                })
                .collect();
        }
        if suspended {
            dto.waiting_for = dto
                .waiting_gates
                .iter()
                .min_by(|a, b| a.since.cmp(&b.since).then_with(|| a.step.cmp(&b.step)))
                .map(|g| WaitingForDto {
                    step: g.step.clone(),
                    kind: if g.kind == "manual" && approval_gates.iter().any(|s| s.0 == g.step) {
                        "environment_approval".to_string()
                    } else {
                        g.kind.clone()
                    },
                });
        }
        out.push(dto);
    }
    Ok(out)
}

impl From<scarab_engine::RunSummary> for RunSummaryDto {
    fn from(s: scarab_engine::RunSummary) -> Self {
        RunSummaryDto {
            id: s.run.0,
            status: run_status_name(s.status).to_string(),
            created_at: s.created_at.0,
            // Total wall time for a terminal run; for an in-flight run this is
            // elapsed-to-last-transition (the UI shows a live ticking elapsed
            // for running runs instead of trusting this frozen value).
            duration_ms: (s.updated_at.0 - s.created_at.0).max(0),
            org: s.tenant.as_ref().map(|(o, _)| o.clone()),
            project: s.tenant.as_ref().map(|(_, p)| p.clone()),
            run_number: s.run_number,
            trigger_kind: s.trigger_kind,
            actor: s.actor,
            git_ref: s.git_ref,
            sha: s.sha,
            pr_number: s.pr_number,
            origin_pr_base: s.pr_base,
            origin_pr_head: s.pr_head,
            pipeline: s.pipeline,
            trigger_title: s.trigger_title,
            deploy: s.deploy,
            environment: s.environment,
            waiting_gates: Vec::new(),
            replaced_by: s.replaced_by.map(|r| r.0),
            failed_steps_count: s.failed_step.as_ref().map(|_| s.failed_steps),
            failed_step: s.failed_step.map(|f| f.0),
            waiting_for: None,
        }
    }
}

/// `POST /v1/secrets` body: define (or overwrite) a secret at a scope. The
/// `value` is **write-only** — no endpoint ever returns it.
#[derive(Debug, Deserialize, ToSchema)]
pub struct PutSecretRequest {
    /// Owning org (required).
    pub org: String,
    /// Repo, for a repo- or environment-scoped secret.
    #[serde(default)]
    pub repo: Option<String>,
    /// Environment, for an environment-scoped secret: with `repo`, that
    /// repository's value for the Environment; without, the org's value for
    /// it, which every repository's Runs there get unless they set their own.
    #[serde(default)]
    pub environment: Option<String>,
    /// Secret name (the key steps reference).
    pub name: String,
    /// Secret value — stored envelope-encrypted, never returned.
    pub value: String,
}

/// Scope selector for listing/deleting secrets (query params).
#[derive(Debug, Deserialize)]
pub struct SecretScopeQuery {
    pub org: String,
    pub repo: Option<String>,
    pub environment: Option<String>,
    /// Secret name — required for delete, ignored for list.
    pub name: Option<String>,
}

/// `GET /v1/secrets` body: the secret **names** at a scope. Values are never
/// listed.
#[derive(Debug, Serialize, ToSchema)]
pub struct SecretListResponse {
    pub names: Vec<String>,
}

/// The column id of the repo-scope default in the coverage matrix (ADR-0060).
///
/// A reserved id rather than a separate field, so a row is one flat
/// `column -> status` map that the UI can index uniformly. An environment named
/// `""` is impossible, so it cannot collide.
pub const REPO_DEFAULT_COLUMN: &str = "";

/// `GET /v1/repos/{org}/{repo}/secrets/matrix` body: the advisory coverage view
/// and the model behind the *editor* for repo-
/// and environment-scoped values. For each key, its **effective** status per
/// column after inheritance; never a value.
#[derive(Debug, Serialize, ToSchema)]
pub struct SecretMatrix {
    /// Column ids in render order: [`REPO_DEFAULT_COLUMN`] first (the repo-scope
    /// default that the environments fall through to), then each environment.
    pub columns: Vec<String>,
    /// The repo's environments, in column order. A subset of `columns` — kept
    /// separate so a client can tell an environment column from the repo one
    /// without reasoning about the reserved id.
    pub environments: Vec<String>,
    pub keys: Vec<SecretMatrixRow>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SecretMatrixRow {
    pub key: String,
    /// `column id -> "set" | "inherited" | "unset" | "silenced"`.
    ///
    /// `set` = a value lives at exactly that scope · `inherited` = none here, but
    /// it resolves from a broader scope · `unset` = resolves to nothing ·
    /// `silenced` = unset **on purpose** (a coverage marker). Only a genuinely
    /// unset cell can be silenced: a marker never hides a real value.
    pub status: std::collections::BTreeMap<String, String>,
    /// For each `inherited` cell, the scope it resolves from — `"repo"`,
    /// `"org"`, or `"org_environment"` (the org's value for that column's
    /// Environment). Lets a cell say *what* it would be overriding, so an
    /// edit reads as "override the repo default" rather than an unexplained
    /// write.
    pub inherited_from: std::collections::BTreeMap<String, String>,
    /// For each `set` cell that hides a broader value, the scope it hides —
    /// `"repo"`, `"org"` or `"org_environment"`. The counterpart of `inherited_from`: a repo key that
    /// the org also defines reads as overriding the org, not as a lone key.
    pub overrides: std::collections::BTreeMap<String, String>,
}

/// `GET /v1/orgs/{org}/secrets/matrix`: the org's keys by scope.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgSecretMatrix {
    /// Column ids in render order: [`REPO_DEFAULT_COLUMN`] (`""`, the org
    /// default) first, then each org Environment.
    pub columns: Vec<String>,
    /// The org's Environments, in column order.
    pub environments: Vec<String>,
    pub keys: Vec<OrgSecretMatrixRow>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OrgSecretMatrixRow {
    pub key: String,
    /// `column id -> "set" | "inherited" | "unset"`: `inherited` is an
    /// Environment column with no org value of its own that falls through to
    /// the org default.
    pub status: std::collections::BTreeMap<String, String>,
    /// `column id -> repositories`, sorted: the repositories that set their
    /// own value in front of that column — their repository default in front
    /// of the org default, their value for an Environment in front of the
    /// org's value for it. An `inherited` column names both: the org default
    /// it falls to is behind each repository default as well. Absent for a
    /// column no repository overrides.
    pub repos_with_own: std::collections::BTreeMap<String, Vec<String>>,
}

/// `PUT …/secrets/matrix/silenced` body — and, as a query, the `DELETE`
/// selector: the one cell to annotate. Omitting `environment` addresses the
/// repo-scope default column. The Project is in the path, so unlike
/// [`SecretScopeQuery`] this carries no org/repo.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SilenceCellRequest {
    pub key: String,
    #[serde(default)]
    pub environment: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct StepStatusDto {
    pub id: String,
    /// The step's key: 12 random characters of lowercase base32, unique
    /// within the run and fixed for its life. A step route's `{step}`
    /// (`/v1/runs/{id}/steps/{step}/…`) names the step by this key, which
    /// needs no percent-encoding, where an authored id such as `amd64/image`
    /// needs a `%2F` that a proxy may rewrite.
    pub key: String,
    pub status: String,
    pub attempts: usize,
    /// Per-attempt detail — the rerun/retry history in append order.
    /// `attempts` is the count; this is the list, so the UI can show retries (a
    /// failed attempt followed by a succeeding one — the durable-execution story)
    /// and fold a step's logs per attempt. Empty until the step first launches.
    #[serde(default)]
    pub attempt_list: Vec<AttemptDto>,
    /// Upstream step ids this step depends on — the DAG in-edges. The
    /// UI folds these into the run's graph view.
    #[serde(default)]
    pub needs: Vec<String>,
    /// `manual`/`timer`/`external` if this step is a gate, else
    /// absent. Gates launch no pod; a waiting
    /// gate holds only the steps that need it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// How this gate's latest wait resolved — its latest `GateResolved` in
    /// the run's journal, never re-derived. Absent for a step that is not a
    /// gate or a gate that has never resolved. A gate re-armed since (a
    /// retry or rerun) keeps showing the old verdict here; compare `attempt`
    /// with the latest of `attempt_list` to tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_resolution: Option<GateResolutionDto>,
    /// Co-located sidecar services this step declares — rendered as
    /// sidecar nodes attached to the step, each with its own log stream (fetched
    /// via `?sidecar=<index>` on the step-logs endpoint). Empty for a step with
    /// no `services:`.
    #[serde(default)]
    pub services: Vec<StepServiceDto>,
    /// Names of pipeline-level shared services this step opts into via `uses:`
    /// — the DAG's service edges. Empty for a step that uses none.
    #[serde(default)]
    pub uses: Vec<String>,
    /// This Step is marked `deploy: true` — the Step of a deploy
    /// Run that deploys. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deploy: bool,
    /// The invoke chain this Step was inlined through, outermost first:
    /// the `origin` the compiler recorded, each library version
    /// marked when it is yanked in the Run's org. Empty for a Step written in
    /// the Pipeline file itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub origin: Vec<run_origin::OriginLinkDto>,
    /// For a `gate: plugin` node: who releases it, its expiry,
    /// its rendered inputs and its typed outputs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_gate: Option<run_origin::PluginGateViewDto>,
    /// This `manual` gate is an **Environment approval gate**:
    /// a Step after it uses the Run's Environment's authority, so releasing
    /// it needs the Environment's approvers and a step-up. Decided at Run
    /// creation. A gate the Environment added has an `origin` link of kind
    /// `environment`. On a Run created before the mark was stored, every
    /// `manual` gate of a Run that names an Environment is one, as the
    /// approve handler judges it. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub environment_approval_gate: bool,
    /// A waiting Environment approval gate whose approvals are in: when the
    /// Environment's wait timer runs out and the gate releases (Unix ms).
    /// Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_release_at: Option<i64>,
    /// A waiting `gate: plugin` node: why its plugin has not answered yet,
    /// as the plugin last said. Absent when the gate is not waiting or the
    /// plugin posted no note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_note: Option<GateNoteDto>,
}

/// A plugin's latest note on its gate's open wait.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateNoteDto {
    /// Text the plugin wrote, at most 1024 bytes. Shown as plain text.
    pub note: String,
    /// Unix-ms the note was stored.
    pub at: i64,
}

/// How a gate's wait resolved: its `GateResolved` journal entry.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateResolutionDto {
    /// `true`: the gate passed and its dependents may run.
    pub passed: bool,
    /// Why — a timer elapsing, an expiry, a rejection's reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Unix-ms the verdict was journalled.
    pub at: i64,
    /// The gate Attempt the verdict closed (`a1`, `a2`, …).
    pub attempt: String,
    /// Who rejected it, for a rejection by request (`external:{step}` for an
    /// external gate's token). Absent for a verdict the engine reached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

/// One of a step's co-located **sidecar services** — a throwaway
/// backing container in the step's own Pod, reachable at `localhost:<port>`.
/// Positional: identified by its `index` in the step's authored `services:`,
/// which is also its container ordinal (`service-{index}`) and the `?sidecar=`
/// selector for its logs. Not a `needs`-able DAG node.
#[derive(Debug, Serialize, ToSchema)]
pub struct StepServiceDto {
    /// Index in the step's `services:` list — the log selector and container ord.
    pub index: usize,
    /// The service OCI image (e.g. `postgres:16`).
    pub image: String,
    /// Container ports the service listens on (all reachable at `localhost:<p>`).
    #[serde(default)]
    pub ports: Vec<u16>,
}

/// One attempt at executing a step — the rerun unit. A step with more
/// than one attempt is one that failed-and-retried (or was restarted); the last
/// attempt carries the current outcome.
#[derive(Debug, Serialize, ToSchema)]
pub struct AttemptDto {
    pub id: String,
    /// When this attempt started (unix-ms).
    pub started_at: i64,
    /// When this attempt ended (unix-ms); `null` while it runs. Read from the
    /// run's event log: the attempt's `AttemptFinished` or `AttemptSuperseded`
    /// entry, or for a `cancelled` attempt the step's cancel (or skip) that
    /// closed it. Also `null` when the log holds no such entry.
    #[schema(required = true)]
    pub finished_at: Option<i64>,
    /// `true` if this attempt ended in a classified failure. A later attempt may
    /// still have succeeded — that divergence is exactly the retry story worth
    /// showing. Retained for back-compat; prefer `outcome` for the full picture
    /// (a `superseded`/`cancelled` attempt is `failed:false` but NOT green).
    pub failed: bool,
    /// Coarse failure kind when `failed`: `infra` | `step` | `timeout` | `lost`
    /// | `config` | `missing-inputs` (an input snapshot gone from every tier —
    /// Rerun/Retry regenerates it; ticket e140121) | `gate` (a gate's wait
    /// resolved failed — e.g. not released within `gate_expires_after`; the
    /// reason is in `failure_detail`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// The executor's human-readable cause for a failed attempt (ticket
    /// 4cf03d7) — e.g. "cold tier refused: connection refused" — alongside the
    /// machine-consumed `failure` class. Absent = the class is the whole story
    /// (or a pre-0041 row). Stored since migration 0041.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_detail: Option<String>,
    /// The attempt's recorded outcome: `running` |
    /// `succeeded` | `failed` | `superseded` | `cancelled`. Unlike `failed` this
    /// distinguishes a *superseded* attempt (a rerun/retry replaced its input
    /// while it was still running and its Pod was torn down) from a genuine
    /// success — so the UI never renders an abandoned attempt green.
    pub outcome: String,
}

/// When each attempt of one run ended, read from the run's event log. The
/// `attempts` table stores no end time; every close of an attempt journals an
/// event in the same transaction, and that event's `at` is the end.
#[derive(Default)]
struct AttemptEnds {
    /// `(step, attempt)` → the `at` of its first `AttemptFinished` or
    /// `AttemptSuperseded`.
    by_attempt: std::collections::HashMap<(String, String), i64>,
    /// step → the `at` of each move to `Cancelled` or `Skipped`, in log order.
    /// A cancelled attempt journals no attempt-keyed event: the step's cancel
    /// (or a gate's "no longer needed" skip) closes it.
    step_closes: std::collections::HashMap<String, Vec<i64>>,
}

impl AttemptEnds {
    fn from_events(events: &[EventKind]) -> Self {
        let mut ends = Self::default();
        for e in events {
            match &e.kind {
                EventPayload::AttemptFinished { step, attempt, .. }
                | EventPayload::AttemptSuperseded { step, attempt, .. } => {
                    ends.by_attempt
                        .entry((step.0.clone(), attempt.0.clone()))
                        .or_insert(e.at.0);
                }
                EventPayload::StepTransitioned { step, to, .. }
                    if matches!(to, StepStatus::Cancelled | StepStatus::Skipped) =>
                {
                    ends.step_closes
                        .entry(step.0.clone())
                        .or_default()
                        .push(e.at.0);
                }
                _ => {}
            }
        }
        ends
    }

    /// When attempt `a` of `step` ended; `None` while it runs.
    fn finished_at(&self, step: &str, a: &scarab_engine::Attempt) -> Option<i64> {
        use scarab_engine::AttemptOutcome;
        if a.outcome == AttemptOutcome::Running {
            return None;
        }
        let own = self
            .by_attempt
            .get(&(step.to_string(), a.id.0.clone()))
            .copied();
        if a.outcome != AttemptOutcome::Cancelled {
            return own;
        }
        // The cancel that closed it is the first step close at or after its
        // start. A Pod that reports in after the cancel may still journal an
        // `AttemptFinished`; the cancel is the earlier of the two.
        let cancel = self
            .step_closes
            .get(step)
            .and_then(|closes| closes.iter().copied().find(|&at| at >= a.started_at.0));
        match (cancel, own) {
            (Some(c), Some(o)) => Some(c.min(o)),
            (c, o) => c.or(o),
        }
    }
}

/// Project a durable [`scarab_engine::Attempt`] to its wire DTO.
/// `finished_at` comes from [`AttemptEnds::finished_at`].
fn attempt_dto(a: &scarab_engine::Attempt, finished_at: Option<i64>) -> AttemptDto {
    let failure = a.failure.as_ref().map(|f| {
        match f {
            scarab_engine::FailureKind::Infra { .. } => "infra",
            scarab_engine::FailureKind::Step => "step",
            scarab_engine::FailureKind::Timeout => "timeout",
            scarab_engine::FailureKind::Lost => "lost",
            scarab_engine::FailureKind::Config => "config",
            scarab_engine::FailureKind::MissingInputs => "missing-inputs",
            scarab_engine::FailureKind::Gate => "gate",
        }
        .to_string()
    });
    AttemptDto {
        id: a.id.0.clone(),
        started_at: a.started_at.0,
        finished_at,
        failed: a.failure.is_some(),
        failure,
        failure_detail: a.failure_detail.clone(),
        // The durable read (storage boundary) already resolved back-compat, so
        // `a.outcome` is authoritative here.
        outcome: a.outcome.as_str().to_string(),
    }
}

/// A **shared service** instance of a run — the evidence a shared
/// service exists and its lifecycle state. A shared service is NOT a DAG node
/// (it has no `needs`, no rerun action), so it is surfaced in a Services panel
/// beside the DAG, never inside it. Keyed `{run, take, name}`; a Rerun's new
/// Take is a fresh instance.
#[derive(Debug, Serialize, ToSchema)]
pub struct ServiceStatusDto {
    /// The declared service name — also its cluster DNS hostname (`<name>:<port>`).
    pub name: String,
    /// Lifecycle: `starting` | `ready` | `running` | `torn-down` | `failed`.
    pub status: String,
    /// The Take generation this instance belongs to (a Rerun opens a new one).
    pub take: i64,
    /// When the instance was born (unix-ms).
    pub created_at: i64,
}

/// Project a durable [`scarab_engine::RunService`] to its wire DTO.
fn service_status_dto(s: &scarab_engine::RunService) -> ServiceStatusDto {
    ServiceStatusDto {
        name: s.name.clone(),
        status: s.status.as_str().to_string(),
        take: s.take,
        created_at: s.created_at.0,
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

pub enum ApiError {
    NotFound,
    /// A 404 whose text tells the caller what to change (e.g. the valid
    /// attempt ids).
    NotFoundWith(String),
    Unauthorized,
    Forbidden,
    BadRequest(String),
    /// The request conflicts with the resource's current state (e.g. rerunning a
    /// step whose dependency has not succeeded, or retrying a non-failed step).
    Conflict(String),
    /// The request is well-formed but the capability does not exist here — e.g. a
    /// forge adapter that cannot enumerate its repos (ADR-0060). Distinct from
    /// `NotFound` (wrong resource) and `BadRequest` (wrong request).
    NotImplemented(String),
    /// Refused for a reason the caller should read — not a missing role
    /// (that is [`ApiError::Forbidden`]) but a policy: a third-party plugin,
    /// a killed installation (ADR-0072).
    Denied(String),
    /// The resource used to exist here and was retired on purpose; the text
    /// says where it went (410). The per-repo environment writes, replaced by
    /// the org-level Environment (ADR-0071).
    Gone(String),
    /// A conditional request's `If-Match` / `If-None-Match` did not hold
    /// (412); the text says why.
    PreconditionFailed(String),
    Db(DbError),
    /// `403 step_up_required` (ADR-0073 §5): a crown-jewel operation without
    /// a valid StepUpConfirmation. JSON body: [`step_up::StepUpRefusal`].
    StepUpRequired(Box<step_up::StepUpRefusal>),
    /// `403 fresh_login_required` (ADR-0073 §2): a FIRST passkey can be
    /// enrolled only from a browser login made in the last 5 minutes.
    /// `login_url` is that login, naming the caller's provider
    /// ([`AppState::fresh_login_url`]).
    FreshLoginRequired {
        login_url: String,
    },
    /// A passkey / step-up ceremony was refused; `code` names the check.
    /// JSON body `{code, message}`.
    Ceremony {
        status: StatusCode,
        code: &'static str,
        message: String,
    },
    /// Too many of something pending (429) — a requester's live
    /// StepUpConfirmationRequests (ADR-0073 §6). The text says what.
    TooManyRequests(String),
    /// A dependency that must work for the request to be safe is down (503):
    /// a crown jewel whose authorisation cannot be recorded does not run.
    Unavailable(String),
    /// A Pipeline that does not compile (400), with each error's fields.
    /// JSON body: [`CompileErrorResponse`].
    Compile(Box<CompileErrorResponse>),
    /// A log body read failed while the index says chunks exist — the bytes are
    /// gone or unreachable, and the reader must be told rather than handed a
    /// plausible blank pane (ADR-0063 part 5: absence is authoritative only when
    /// the index records no chunks).
    LogRead(crate::logs::LogError),
    /// The server failed in a way that is neither the database nor the log
    /// store (500), e.g. a webhook delivery's task stopped. The text says what.
    Internal(String),
    /// A forge this request depends on could not be read (502): a webhook
    /// delivery whose Pipeline files could not be read and that created
    /// nothing. The text says what to do.
    BadGateway(String),
}

impl From<DbError> for ApiError {
    fn from(e: DbError) -> Self {
        ApiError::Db(e)
    }
}

impl From<crate::logs::LogError> for ApiError {
    fn from(e: crate::logs::LogError) -> Self {
        ApiError::LogRead(e)
    }
}

impl From<DispatchError> for ApiError {
    fn from(e: DispatchError) -> Self {
        match e {
            // A DB failure is a 500; everything else is a caller-facing 4xx
            // (fail-closed, no run created).
            DispatchError::Db(d) => ApiError::Db(d),
            DispatchError::PipelineNotFound(_) => ApiError::NotFound,
            // ADR-0071 §2, §10: the caller may dispatch, but the Environment
            // does not let this Project deploy — a policy refusal (403) with
            // the actionable text, not a malformed request.
            refused @ (DispatchError::UnknownEnvironment { .. }
            | DispatchError::NotEligible { .. }
            | DispatchError::PolicyDenied { .. }
            | DispatchError::LibraryYanked(_)
            | DispatchError::ForgeToken(_)
            | DispatchError::Sandbox(_)
            | DispatchError::MissingApprovalGate(_)) => ApiError::Denied(refused.to_string()),
            other => ApiError::BadRequest(other.to_string()),
        }
    }
}

/// Where a `fresh_login_required` refusal sends the browser: a fresh login
/// that lands on passkey enrollment (ADR-0073 §2, §10). The refusal adds the
/// caller's `provider` ([`AppState::fresh_login_url`]).
pub const FRESH_LOGIN_URL: &str = "/v1/auth/login?next=/settings/security%3Fenroll%3D1";

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            ApiError::NotFound => (StatusCode::NOT_FOUND, "not found").into_response(),
            ApiError::NotFoundWith(m) => (StatusCode::NOT_FOUND, m).into_response(),
            ApiError::Unauthorized => {
                (StatusCode::UNAUTHORIZED, "authentication required").into_response()
            }
            ApiError::Forbidden => (StatusCode::FORBIDDEN, "insufficient role").into_response(),
            ApiError::Denied(m) => (StatusCode::FORBIDDEN, m).into_response(),
            ApiError::Gone(m) => (StatusCode::GONE, m).into_response(),
            ApiError::PreconditionFailed(m) => (StatusCode::PRECONDITION_FAILED, m).into_response(),
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, m).into_response(),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, m).into_response(),
            ApiError::NotImplemented(m) => (StatusCode::NOT_IMPLEMENTED, m).into_response(),
            ApiError::Db(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, format!("db error: {e}")).into_response()
            }
            ApiError::LogRead(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("log storage read failed: {e}"),
            )
                .into_response(),
            ApiError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
            ApiError::BadGateway(m) => (StatusCode::BAD_GATEWAY, m).into_response(),
            ApiError::StepUpRequired(refusal) => refusal.into_response(),
            ApiError::FreshLoginRequired { login_url } => (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "code": "fresh_login_required",
                    "message": "Log in again to enroll your first passkey (within 5 minutes of \
                                signing in).",
                    "login_url": login_url,
                })),
            )
                .into_response(),
            ApiError::Ceremony {
                status,
                code,
                message,
            } => (
                status,
                Json(serde_json::json!({ "code": code, "message": message })),
            )
                .into_response(),
            ApiError::Unavailable(m) => (StatusCode::SERVICE_UNAVAILABLE, m).into_response(),
            ApiError::Compile(body) => (StatusCode::BAD_REQUEST, Json(*body)).into_response(),
            ApiError::TooManyRequests(m) => (StatusCode::TOO_MANY_REQUESTS, m).into_response(),
        }
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// Create and durably persist a new run from an inline pipeline.
#[utoipa::path(
    post,
    path = "/v1/runs",
    request_body = CreateRunRequest,
    responses((status = 201, description = "Run created", body = CreateRunResponse))
)]
async fn create_run(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateRunRequest>,
) -> Result<(StatusCode, Json<CreateRunResponse>), ApiError> {
    // The caller, for the DelegationTrail its Run's start records (ADR-0086
    // §6). Global roles only: an inline Run names no org or Project.
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, None).await?;
    // No `run.create` Policy is consulted (ADR-0075): an inline Run names no org or Project.
    refuse_nul_reason(req.reason.as_deref())?;

    // Resolve launch parameters against the declared interface BEFORE creating
    // the run (ADR-0043): coerce to declared types, apply defaults, validate
    // fail-closed, reject unknown/missing. A bad supply is a 400 with a
    // per-parameter message and creates **no** run.
    let resolved = scarab_pipeline::params::resolve_params(&req.pipeline.interface, &req.params)
        .map_err(|e| ApiError::BadRequest(format!("invalid launch parameters: {e}")))?;

    // ADR-0074 removed DeploymentRequests and DeploymentGates with the
    // Deployment record: refuse them with the replacement, before any run
    // exists, rather than drop them silently.
    for step in &req.pipeline.steps {
        let requests = step
            .deployment_requests
            .as_ref()
            .is_some_and(|v| !(v.is_null() || v.as_array().is_some_and(Vec::is_empty)));
        let deployment_gate = step.gate.as_ref().and_then(|g| g.as_str()) == Some("deployment");
        if requests || deployment_gate {
            return Err(ApiError::BadRequest(format!(
                "step `{}`: {}",
                step.id,
                scarab_pipeline::RETIRED_DEPLOYMENTS
            )));
        }
    }

    // Same retry bound the YAML compiler enforces (ADR-0047): a liveness bound,
    // rejected before any run exists.
    for step in &req.pipeline.steps {
        if let Some(retry) = &step.retry {
            if !(1..=10).contains(&retry.max) {
                return Err(ApiError::BadRequest(format!(
                    "step `{}`: `retry.max` must be between 1 and 10 (got {}) — retry re-runs \
                     the whole step at-least-once; enable only if the step is idempotent or \
                     fenced against a cooperating sink",
                    step.id, retry.max
                )));
            }
        }
    }

    // Admit + translate EVERY step before persisting anything: a request the
    // API rejects (4xx) must create **no** run. Admitting inside the persist
    // loop used to leave a rejected multi-step request half-created — its
    // already-persisted steps schedulable despite the caller's 400.
    let mut admitted_steps: Vec<(StepId, StepSpec, Vec<StepId>)> = Vec::new();
    for step in &req.pipeline.steps {
        // Admit the step's privilege request (ADR-0039), same as the trigger path.
        // An inline API run carries no Environment, so governed grants
        // (add-capabilities/privileged) are rejected fail-closed — but the
        // self-service `run_as_root` grant is honored (it stays inside the
        // caps-dropped, unprivileged sandbox). The hardened floor always applies.
        // The sandbox is admitted from an installed library the org trusts
        // (ADR-0018, amendment of 2026-11-12); an inline run has neither.
        if step.security.as_ref().is_some_and(|s| s.sandbox.is_some()) {
            return Err(ApiError::BadRequest(format!(
                "step `{}`: `security.sandbox` is only for a Step from an installed library \
                 the org trusts for it, and an inline run has none",
                step.id
            )));
        }
        let admitted = admit_step_grants(None, step.security.as_ref(), &step.image, false)
            .map_err(|v| {
                ApiError::BadRequest(format!(
                    "step `{}`: privilege request rejected: {}",
                    step.id,
                    v.join("; ")
                ))
            })?;
        // ADR-0055: a raw k8s_overlay carries no authority. An inline API run
        // targets no Environment, so any overlay is rejected fail-closed.
        let k8s_overlay =
            admit_k8s_overlay(None, step.k8s_overlay.as_ref(), false, &st.author_overlay).map_err(
                |v| ApiError::BadRequest(format!("step `{}`: {}", step.id, v.join("; "))),
            )?;
        // An inline step has no `registry_auth`.
        let refused = placement_profile_refusals(
            st.placement.as_deref(),
            &step.id,
            &step.placement_profiles,
            false,
        );
        if !refused.is_empty() {
            return Err(ApiError::BadRequest(refused.join("; ")));
        }
        let spec = StepSpec {
            image: step.image.clone(),
            command: step.command.clone(),
            env: step
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            // File-only: an inline run has no deploy context, so no secret
            // resolves for it anyway.
            secrets: step.secrets.iter().map(|k| k.as_str().into()).collect(),
            run_as_root: admitted.run_as_root,
            run_as_user: step.security.as_ref().and_then(|s| s.non_root_uid()),
            add_capabilities: admitted.add_capabilities,
            privileged: admitted.privileged,
            timeout_seconds: step.timeout,
            workspace_inputs: vec![],
            workspace_outputs: step.outputs.clone().unwrap_or_default(),
            // No cache on the inline `POST /v1/runs` escape hatch: such runs
            // are untenanted (no `runs.project`), and the cache mapping is
            // project-namespaced — the scheduler would disable it anyway.
            cache: None,
            forge_token: None,
            sandbox: None,
            registry_auth: None,
            build: None,
            artifacts: vec![],
            placement_profiles: step.placement_profiles.clone(),
            resources: step.resources.clone(),
            k8s_overlay,
            oidc_token: None,
            resolved_secrets: Default::default(),
            services: step.services.clone(),
            uses: step.uses.clone(),
            // The inline `POST /v1/runs` escape hatch takes steps directly (no
            // matrix expansion), so there is never a coordinate here.
            matrix_values: Default::default(),
            scope: None,
        };
        let needs: Vec<StepId> = step.needs.iter().map(|n| StepId(n.clone())).collect();
        admitted_steps.push((StepId(step.id.clone()), spec, needs));
    }

    let now = st.clock.now().await;
    let run = new_run_id();

    // Out of the scheduler's work list until its steps and their `inputs:`
    // are all written (`end_run_creation` below), as in `persist_run_from_ir`.
    st.db
        .begin_run_creation(&run, req.pipeline.ir_version, EVENT_VERSION, now)
        .await?;
    let written: Result<(), DbError> = async {
        // Store the compiled IR on the run — self-describing (ADR-0022).
        let ir = serde_json::to_value(&req.pipeline).map_err(|e| DbError::Other(e.to_string()))?;
        st.db.store_run_ir(&run, &ir).await?;
        // Freeze the resolved params on the run so every step's interpolation
        // (`${{ inputs.… }}`) and `SCARAB_PARAM_*` env re-derive deterministically.
        st.db.set_run_params(&run, &resolved).await?;
        // The Headline (ADR-0057 §3): an optional dispatch reason for this inline
        // `api`-style run. This path builds no forge `Event`, so the reason is capped
        // + stamped directly (the same cap `Event::trigger_title` applies). Stamped
        // only when supplied; no requiredness check here (thread D). Display/audit
        // only — never in the CEL/interpolation context.
        if let Some(title) = req
            .reason
            .as_deref()
            .and_then(scarab_forge::cap_trigger_title)
        {
            st.db.set_run_trigger_title(&run, &title).await?;
        }
        // How the start arrived when a token made it (ADR-0086 §6).
        if let Some(via) = caller.delegation_trail() {
            st.db.set_run_origin_via(&run, &via).await?;
        }
        st.db
            .append_event(&EventKind {
                version: EVENT_VERSION,
                run: run.clone(),
                kind: EventPayload::RunCreated,
                at: now,
            })
            .await?;

        for (id, spec, needs) in &admitted_steps {
            st.db
                .create_step_run(&run, id, Some(spec), needs, now)
                .await?;
        }
        // Explicit input workspaces (ADR-0007): thread the authored `inputs:` subset
        // so the scheduler honors it at launch (workspace materialization) and in the
        // skip-if-unchanged signature — the same threading the trigger path does in
        // `persist_run_from_ir`. Absent = implicit-by-default (all needs). Without
        // this the inline `POST /v1/runs` path silently dropped the selection.
        for step in &req.pipeline.steps {
            if let Some(inputs) = &step.inputs {
                let inputs: Vec<StepId> = inputs.iter().map(|i| StepId(i.clone())).collect();
                st.db
                    .set_step_inputs(&run, &StepId(step.id.clone()), &inputs)
                    .await?;
            }
        }
        Ok(())
    }
    .await;
    if !end_run_creation(st.db.as_ref(), &run, now, written).await? {
        // The creation sweep ended it while it was being written.
        return Err(ApiError::Db(DbError::Conflict));
    }

    Ok((
        StatusCode::CREATED,
        Json(CreateRunResponse {
            id: run.0,
            status: run_status_name(RunStatus::Pending).to_string(),
        }),
    ))
}

/// `409` when `owner/name` is bound but its connection no longer reaches it
/// (the GitHub App's installation stopped covering it): a Run of it could
/// not read its Pipeline, clone or post a status, so none is started.
async fn refuse_unreachable_repo(st: &AppState, owner: &str, name: &str) -> Result<(), ApiError> {
    let Some(connections) = st.connections.as_ref() else {
        return Ok(());
    };
    let repo = scarab_forge::RepoRef {
        owner: owner.to_string(),
        name: name.to_string(),
    };
    let resolved = connections
        .resolve(&repo)
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
    if let Some(since) = resolved.and_then(|r| r.unreachable_since) {
        return Err(ApiError::Conflict(format!(
            "{owner}/{name} is unreachable since {since} (unix ms): its forge connection no \
             longer covers it, so no run can start. Add it back to the GitHub App's \
             installation, or disable it to remove it from Scarab."
        )));
    }
    Ok(())
}

/// Dispatch a named repo pipeline at a ref. Authorized as a
/// write (like [`create_run`]); a dispatch is a *trigger*, so a deploy pipeline
/// still hits its Environment's protection rules at admission. Returns the new
/// run id (mirrors [`CreateRunResponse`]); creates **no** run on any error.
#[utoipa::path(
    post,
    path = "/v1/repos/{org}/{repo}/dispatch",
    params(
        ("org" = String, Path, description = "repo owner"),
        ("repo" = String, Path, description = "repo name")
    ),
    request_body = DispatchRequest,
    responses(
        (status = 201, description = "Run created", body = CreateRunResponse),
        (status = 409, description = "the repository is unreachable: its forge connection no longer covers it"),
        (status = 403, description = "the caller may not dispatch, the pipeline's Environment does not exist in the org or does not admit this project, or a run.create Policy denied the Run; the body says why. No run is created")
    )
)]
async fn dispatch(
    State(st): State<AppState>,
    Path((org, repo)): Path<(String, String)>,
    headers: HeaderMap,
    Json(req): Json<DispatchRequest>,
) -> Result<(StatusCode, Json<CreateRunResponse>), ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, Some(&scope)).await?;
    let principal = caller.principal.clone();
    refuse_nul_reason(req.reason.as_deref())?;
    refuse_unreachable_repo(&st, &org, &repo).await?;

    // Dispatch rides the read-at-ref machinery, so a forge must be wired.
    let forge = st
        .forge
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no forge configured".into()))?;

    let run = dispatch_run_via(
        forge.as_ref(),
        st.db.as_ref(),
        st.clock.as_ref(),
        st.admission_ports(),
        // The Actor of a dispatch is the Principal's handle (ADR-0080 §4):
        // what `when: event.actor == …` compares and the Runs list shows.
        principal.handle().to_string(),
        scarab_forge::RepoRef {
            owner: org,
            name: repo,
        },
        req.r#ref,
        req.pipeline,
        req.params,
        req.kind,
        req.reason,
        // How the dispatch arrived (ADR-0086 §6): the token, when one made it.
        caller.delegation_trail(),
    )
    .await
    .map_err(ApiError::from)?;

    Ok((
        StatusCode::CREATED,
        Json(CreateRunResponse {
            id: run.0,
            status: run_status_name(RunStatus::Pending).to_string(),
        }),
    ))
}

/// The name a Run of the pipeline at `path` is stamped with: its `name:`,
/// else the bare file name, cut to [`RUN_PIPELINE_NAME_MAX`] characters.
/// Commit statuses and `on: upstream:` use it.
fn run_pipeline_name(ir: &scarab_pipeline::PipelineIr, path: &str) -> String {
    cap_pipeline_name(ir.name.as_deref().unwrap_or(&bare_pipeline_name(path)))
}

/// The most characters of a pipeline name a Run is stamped with. The
/// `name:` is the Pipeline file's text, a fork pull request's included, and
/// every runs-list row carries the stamped name, so a longer one is cut
/// rather than sent whole on each poll. The compiler accepts any length.
const RUN_PIPELINE_NAME_MAX: usize = 200;

/// `name` cut to [`RUN_PIPELINE_NAME_MAX`] characters on a char boundary:
/// the pipeline name a Run is stamped with, and the form an `on: upstream:`
/// pipeline name is compared to a stamped name in.
pub(crate) fn cap_pipeline_name(name: &str) -> String {
    match name.char_indices().nth(RUN_PIPELINE_NAME_MAX) {
        Some((end, _)) => name[..end].to_string(),
        None => name.to_string(),
    }
}

/// The paths a push from `before` to `after` changed, from the forge's
/// compare API (ADR-0081), waiting at most
/// [`CHANGED_FILES_TIMEOUT_SECS`](scarab_forge::CHANGED_FILES_TIMEOUT_SECS)
/// for the whole call, the adapter's rate-limit waits included. A failed,
/// slow or incomplete answer is "unknown", never a refused trigger and never
/// the payload's own commit lists: the `when:` that wanted the paths counts
/// as true, and the Run says why.
async fn push_paths(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    before: &str,
    after: &str,
) -> scarab_forge::ChangedPaths {
    use scarab_forge::{ChangedPaths, PathsUnknown};
    let wait = std::time::Duration::from_secs(scarab_forge::CHANGED_FILES_TIMEOUT_SECS);
    let Ok(answer) =
        tokio::time::timeout(wait, forge.push_changed_paths(repo, before, after)).await
    else {
        tracing::warn!(
            org = %repo.owner,
            project = %repo.name,
            after,
            "comparing a push's commits timed out; its changed paths are unknown"
        );
        return ChangedPaths::Unknown(PathsUnknown::TimedOut);
    };
    if let ChangedPaths::Unknown(why) = &answer {
        tracing::info!(
            org = %repo.owner,
            project = %repo.name,
            after,
            reason = %why.reason(),
            "a push's changed paths are unknown"
        );
    }
    answer
}

/// The paths pull request `number` changes, from the forge's files API
/// (git-bug 418f55e), waiting at most
/// [`CHANGED_FILES_TIMEOUT_SECS`](scarab_forge::CHANGED_FILES_TIMEOUT_SECS).
/// A failed or slow request is "unknown", never a refused trigger: the `when:` that wanted the paths counts as true, and the Run
/// says why.
async fn pull_request_paths(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    number: u64,
) -> scarab_forge::ChangedPaths {
    use scarab_forge::{ChangedPaths, PathsUnknown};
    let wait = std::time::Duration::from_secs(scarab_forge::CHANGED_FILES_TIMEOUT_SECS);
    let Ok(answer) = tokio::time::timeout(wait, forge.pull_request_files(repo, number)).await
    else {
        tracing::warn!(
            org = %repo.owner,
            project = %repo.name,
            pull_request = number,
            "listing a pull request's files timed out; its changed paths are unknown"
        );
        return ChangedPaths::Unknown(PathsUnknown::TimedOut);
    };
    match answer {
        Ok(Some(files)) => ChangedPaths::from_paths(files),
        Ok(None) => ChangedPaths::Unknown(PathsUnknown::TooMany {
            limit: scarab_forge::CHANGED_PATHS_MAX,
        }),
        Err(e) => {
            tracing::warn!(
                org = %repo.owner,
                project = %repo.name,
                pull_request = number,
                error = %e,
                "listing a pull request's files failed; its changed paths are unknown"
            );
            ChangedPaths::Unknown(PathsUnknown::ForgeError)
        }
    }
}

/// Record on `run` that a `when:` needed `event.changed_paths` while they
/// were unknown, and so counted as true (git-bug 418f55e): one line in the
/// Run's event log naming the reason and where, so a path filter that was
/// not applied is never silent. Nothing is recorded when the paths are known
/// or no `when:` needed them. Best effort, like the follow-up record.
pub(crate) async fn record_path_filter_note(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    ir: &scarab_pipeline::PipelineIr,
    kind: &str,
    ctx: &serde_json::Value,
    paths: &scarab_forge::ChangedPaths,
) {
    let scarab_forge::ChangedPaths::Unknown(why) = paths else {
        return;
    };
    let places = match scarab_pipeline::changed_paths_unapplied(ir, kind, ctx) {
        Ok(p) if !p.is_empty() => p,
        _ => return,
    };
    let note = format!(
        "changed paths unknown: {}; the path filter in `when:` was not applied ({})",
        why.reason(),
        places.join(", ")
    );
    let recorded = db
        .append_event(&EventKind {
            version: EVENT_VERSION,
            run: run.clone(),
            kind: EventPayload::Raw(serde_json::json!({ "note": note })),
            at: clock.now().await,
        })
        .await;
    if let Err(e) = recorded {
        tracing::warn!(run = %run.0, error = %e, "recording a Run's path filter note failed");
    }
}

/// Record on `run` the files among `files` whose `on: upstream:` follows
/// the pipeline `name`, so its `run_finished` reads only those (none: no
/// forge read at all). Best effort: without the record, the follow-up
/// drain reads `.scarab/` at the Run's commit itself.
async fn record_followups(
    db: &dyn Db,
    run: &RunId,
    name: &str,
    files: &[(String, String)],
    at: Timestamp,
) {
    let paths: Vec<&str> = files
        .iter()
        .filter(|(_, yaml)| {
            scarab_pipeline::upstream_pipeline_of(yaml).map(|p| cap_pipeline_name(&p))
                == Some(name.to_string())
        })
        .map(|(path, _)| path.as_str())
        .collect();
    let recorded = db
        .append_event(&EventKind {
            version: EVENT_VERSION,
            run: run.clone(),
            kind: EventPayload::Raw(serde_json::json!({ "followups": paths })),
            at,
        })
        .await;
    if let Err(e) = recorded {
        tracing::warn!(run = %run.0, error = %e, "recording a Run's follow-ups failed");
    }
}

/// The bare selection name of a `.scarab/<name>.{yaml,yml}` pipeline (ADR-0043
/// catalog): strip the `.scarab/` prefix and the extension. This is what the
/// catalog reports and what the describe/dispatch calls accept as `pipeline`
/// (the path-addressable interface endpoint needs a slash-free segment, and
/// [`dispatch_candidate_paths`] re-derives the `.yaml`/`.yml` candidates).
fn bare_pipeline_name(path: &str) -> String {
    let p = path.strip_prefix(&format!("{CONFIG_DIR}/")).unwrap_or(path);
    p.strip_suffix(".yaml")
        .or_else(|| p.strip_suffix(".yml"))
        .unwrap_or(p)
        .to_string()
}

/// The manually-dispatchable catalog at a ref. Resolves `ref` to a
/// concrete commit (echoed back), enumerates every `.scarab/*.{yaml,yml}` at it
/// (direct children only — `.scarab/lib/**` is excluded, mirroring webhook
/// discovery, and so is a file marked `kind: library`), and reports each
/// pipeline's `manual`/`api` opt-in from a
/// **lightweight `on:`-only parse** (no `invoke:` pre-fetch, no full compile —
/// that cost is deferred to the on-selection interface read). A single file that
/// fails to parse is flagged with an `error` rather than failing the whole list;
/// an absent `.scarab/` yields an empty catalog, not an error. Read capability.
#[utoipa::path(
    get,
    path = "/v1/repos/{org}/{repo}/pipelines",
    params(
        ("org" = String, Path, description = "repo owner"),
        ("repo" = String, Path, description = "repo name"),
        ("ref" = Option<String>, Query, description = "ref to read the config at (default HEAD)")
    ),
    responses((status = 200, description = "dispatch catalog at the resolved commit", body = PipelineCatalogResponse))
)]
async fn list_pipelines(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    Query(q): Query<PipelineRefQuery>,
) -> Result<Json<PipelineCatalogResponse>, ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let forge = st
        .forge
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no forge configured".into()))?;
    let repo = scarab_forge::RepoRef {
        owner: org,
        name: repo,
    };

    // Resolve the ref to a concrete commit; the catalog reflects exactly it.
    let sha = forge
        .latest_commit(&repo, &q.r#ref)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .sha;

    // Enumerate the pipeline files. An absent `.scarab/` (a forge API miss) is an
    // empty catalog, not an error — the same tolerance webhook discovery has.
    let entries = match forge.list_dir_at_ref(&repo, &sha, CONFIG_DIR).await {
        Ok(e) => e,
        Err(scarab_forge::ForgeError::Api(_)) => Vec::new(),
        Err(e) => return Err(ApiError::BadRequest(e.to_string())),
    };
    let mut paths: Vec<String> = entries
        .into_iter()
        .filter(|p| is_pipeline_file(p))
        .collect();
    paths.sort();

    let mut pipelines = Vec::with_capacity(paths.len());
    for path in paths {
        let name = bare_pipeline_name(&path);
        let entry = match forge.read_file_at_ref(&repo, &sha, &path).await {
            Ok(bytes) => match String::from_utf8(bytes) {
                // A library is not dispatchable (ADR-0076 §2): leave it out.
                Ok(yaml) if scarab_pipeline::is_library(&yaml) => continue,
                // Lightweight: parse only the `on:` block (ADR-0043 §4).
                Ok(yaml) => match scarab_pipeline::triggers_of(&yaml) {
                    Ok(triggers) => CatalogEntry {
                        name,
                        manual: triggers.0.contains_key("manual"),
                        api: triggers.0.contains_key("api"),
                        error: None,
                    },
                    Err(e) => CatalogEntry {
                        name,
                        manual: false,
                        api: false,
                        error: Some(e.to_string()),
                    },
                },
                Err(_) => CatalogEntry {
                    name,
                    manual: false,
                    api: false,
                    error: Some("config is not valid UTF-8".into()),
                },
            },
            // A file that vanished between list and read → skip it.
            Err(scarab_forge::ForgeError::Api(_) | scarab_forge::ForgeError::NotFound(_)) => {
                continue
            }
            Err(e) => return Err(ApiError::BadRequest(e.to_string())),
        };
        pipelines.push(entry);
    }

    Ok(Json(PipelineCatalogResponse { sha, pipelines }))
}

/// `GET /v1/repos/{org}/{repo}/refs?q=` — the repo's branches and tags for a
/// searchable ref picker, backed by the repo's `ForgeConnection`.
/// `q`, when set, is a case-insensitive substring the ref name must contain
/// (applied by the adapter, since neither forge's list API takes a search
/// param). Branches sort before tags, each group name-ascending, so the picker
/// order is stable regardless of forge return order. Scoped to branches + tags.
/// Read capability.
#[utoipa::path(
    get,
    path = "/v1/repos/{org}/{repo}/refs",
    params(
        ("org" = String, Path, description = "repo owner"),
        ("repo" = String, Path, description = "repo name"),
        ("q" = Option<String>, Query, description = "case-insensitive substring the ref name must contain")
    ),
    responses((status = 200, description = "the repo's branches and tags", body = RefsResponse))
)]
async fn list_refs(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    Query(q): Query<RefsQuery>,
) -> Result<Json<RefsResponse>, ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let forge = st
        .forge
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no forge configured".into()))?;
    let repo = scarab_forge::RepoRef {
        owner: org,
        name: repo,
    };

    let mut refs = forge
        .list_refs(&repo, q.q.as_deref())
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    // Branches before tags, each group name-sorted — a stable picker order.
    let rank = |k: &scarab_forge::RefKind| matches!(k, scarab_forge::RefKind::Tag) as u8;
    refs.sort_by(|a, b| {
        rank(&a.kind)
            .cmp(&rank(&b.kind))
            .then_with(|| a.name.cmp(&b.name))
    });

    let refs = refs
        .into_iter()
        .map(|r| RefDto {
            kind: match r.kind {
                scarab_forge::RefKind::Branch => "branch",
                scarab_forge::RefKind::Tag => "tag",
            }
            .to_string(),
            name: r.name,
            short_sha: r.sha.chars().take(7).collect(),
        })
        .collect();

    // Best-effort: a forge that cannot name the default branch still lists
    // its refs, and the picker falls back to `HEAD`.
    let default_branch = match forge.default_branch(&repo).await {
        Ok(branch) => Some(branch),
        Err(e) => {
            tracing::warn!(
                repo = %format!("{}/{}", repo.owner, repo.name),
                error = %e,
                "could not read the default branch for the ref picker"
            );
            None
        }
    };

    Ok(Json(RefsResponse {
        refs,
        default_branch,
    }))
}

/// The compiled, typed launch-parameter schema for one selected pipeline
/// — the on-selection describe. Resolves `ref` to a concrete
/// commit (echoed back), reads the named pipeline there, and **fully compiles**
/// it (reusing the shared [`prefetch_libs_and_compile`] — this is where the
/// lib-prefetch cost is justified), returning `interface.inputs` as typed
/// [`ParamSpec`](scarab_pipeline::ParamSpec)s. The response is a pure function of
/// the compiled IR — the same path dispatch rides, no parallel parser — so a
/// compile error surfaces as a structured 4xx (never a 500), identical to
/// dispatch. Read capability.
#[utoipa::path(
    get,
    path = "/v1/repos/{org}/{repo}/pipelines/{name}/interface",
    params(
        ("org" = String, Path, description = "repo owner"),
        ("repo" = String, Path, description = "repo name"),
        ("name" = String, Path, description = "pipeline name (bare, e.g. `deploy`)"),
        ("ref" = Option<String>, Query, description = "ref to read the config at (default HEAD)")
    ),
    responses(
        (status = 200, description = "the compiled typed parameter schema", body = PipelineInterfaceResponse),
        (status = 404, description = "no pipeline by that name at the ref"),
        (status = 400, description = "the pipeline failed to compile: each error with its fields", body = CompileErrorResponse)
    )
)]
async fn pipeline_interface(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo, name)): Path<(String, String, String)>,
    Query(q): Query<PipelineRefQuery>,
) -> Result<Json<PipelineInterfaceResponse>, ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let forge = st
        .forge
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no forge configured".into()))?;
    let forge = forge.as_ref();
    let repo = scarab_forge::RepoRef {
        owner: org,
        name: repo,
    };

    // Resolve the ref → SHA (echoed back), read the named pipeline there, and
    // fully compile — mapping each failure to a structured 4xx via DispatchError
    // (the same shape dispatch uses: not-found → 404, compile/forge → 400).
    let mut resolved: Option<String> = None;
    let interface = async {
        let sha = forge
            .latest_commit(&repo, &q.r#ref)
            .await
            .map_err(DispatchError::Forge)?
            .sha;
        resolved = Some(sha.clone());
        let (_, yaml) = read_named_pipeline(forge, &repo, &sha, &name).await?;
        let installed =
            installed_libraries(st.libraries.as_deref(), st.plugins.as_deref(), &repo.owner)
                .await
                .map_err(DispatchError::Db)?;
        let ir = prefetch_libs_and_compile(forge, &repo, &sha, &yaml, &installed).await?;
        Ok::<_, DispatchError>(PipelineInterfaceResponse {
            sha,
            manual: ir.triggers.0.contains_key("manual"),
            api: ir.triggers.0.contains_key("api"),
            inputs: ir.interface.inputs,
        })
    }
    .await;

    match interface {
        Ok(i) => Ok(Json(i)),
        // A compile failure answers with each error's fields (ADR-0076), so
        // the form can show what is wrong and the fix line by line.
        Err(DispatchError::Pipeline(text)) => Err(ApiError::Compile(Box::new(
            CompileErrorResponse::from_text(format!("pipeline: {text}"), resolved),
        ))),
        Err(e) => Err(e.into()),
    }
}

/// One compile error with the fields a reader acts on: the Step,
/// the command index and the template it reads, and for a library Step the
/// library and the caller's binding. `message` is the compiler's text.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CompileErrorDto {
    /// `command_value` (a `command` argument reads free text from outside
    /// the Pipeline), `script_template` (a `${{ … }}` in a script) or
    /// `other`.
    pub kind: String,
    /// The Step in the Pipeline file; for a library Step, the invoke Step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// For a library Step: the library (its installed name or a path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    /// For a library Step: its id inside the library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_index: Option<u32>,
    /// The `${{ … }}` the argument reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<String>,
    /// For a library Step: the library input the caller binds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// For a library Step: the caller's `with:` value for `input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound: Option<String>,
    pub message: String,
}

impl From<scarab_pipeline::diagnostic::Diagnostic> for CompileErrorDto {
    fn from(d: scarab_pipeline::diagnostic::Diagnostic) -> Self {
        use scarab_pipeline::diagnostic::DiagnosticKind;
        CompileErrorDto {
            kind: match d.kind {
                DiagnosticKind::CommandValue => "command_value",
                DiagnosticKind::ScriptTemplate => "script_template",
                DiagnosticKind::Other => "other",
            }
            .to_string(),
            step: d.step,
            library: d.library,
            library_step: d.library_step,
            command_index: d.command_index.and_then(|i| u32::try_from(i).ok()),
            read: d.read,
            input: d.input,
            bound: d.bound,
            message: d.message,
        }
    }
}

/// `400` body for a Pipeline that does not compile: the whole text, as a
/// plain-text 400 carried it before, and each error with its fields.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CompileErrorResponse {
    /// Always `compile_failed`.
    pub code: String,
    pub message: String,
    /// The commit the Pipeline was read at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    pub errors: Vec<CompileErrorDto>,
}

impl CompileErrorDto {
    /// A refusal that is not a compile error: its message only.
    pub fn other(message: String) -> Self {
        CompileErrorDto {
            kind: "other".into(),
            step: None,
            library: None,
            library_step: None,
            command_index: None,
            read: None,
            input: None,
            bound: None,
            message,
        }
    }
}

impl CompileErrorResponse {
    /// The response for a compile failure's text.
    pub fn from_text(message: String, sha: Option<String>) -> Self {
        CompileErrorResponse {
            code: "compile_failed".into(),
            errors: compile_errors(&message),
            message,
            sha,
        }
    }
}

/// Each compile error in a compile failure's text, with its fields.
pub fn compile_errors(text: &str) -> Vec<CompileErrorDto> {
    let text = text.strip_prefix("pipeline: ").unwrap_or(text);
    scarab_pipeline::diagnostic::diagnostics(text)
        .into_iter()
        .map(Into::into)
        .collect()
}

/// Query for [`list_runs`]: an optional page size and org.
#[derive(Debug, Deserialize)]
pub struct ListRunsQuery {
    /// Max runs to return (default [`DEFAULT_RUNS_LIMIT`], capped at [`MAX_RUNS_LIMIT`]).
    pub limit: Option<u32>,
    /// Only the runs of this org, filtered before `limit`. Absent = every
    /// org; present but empty is a 400.
    pub org: Option<String>,
}

/// Query for [`list_repo_runs`]: a page size plus an optional Environment.
#[derive(Debug, Deserialize)]
pub struct ListRepoRunsQuery {
    /// Max runs to return (default [`DEFAULT_RUNS_LIMIT`], capped at [`MAX_RUNS_LIMIT`]).
    pub limit: Option<u32>,
    /// Only the deploy runs into this Environment (ADR-0074 §2). Absent = every
    /// run; present but empty is a 400, never a silent "match nothing".
    pub environment: Option<String>,
    /// `true`: only deploy Runs; `false`: only the rest (ADR-0074 §2). Absent =
    /// every run.
    pub deploy: Option<bool>,
}

/// Default page size for `GET /v1/runs`.
const DEFAULT_RUNS_LIMIT: u32 = 50;
/// Upper bound so a client can't request an unbounded scan.
const MAX_RUNS_LIMIT: u32 = 200;

/// The most recent runs, newest first — the runs-list view.
#[utoipa::path(
    get,
    path = "/v1/runs",
    params(
        ("limit" = Option<u32>, Query, description = "max runs to return (default 50, max 200)"),
        ("org" = Option<String>, Query, description = "only this org's runs, applied before `limit`; must not be empty")
    ),
    responses(
        (status = 200, body = RunListResponse),
        (status = 400, description = "`org` present but empty")
    )
)]
async fn list_runs(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListRunsQuery>,
) -> Result<Json<RunListResponse>, ApiError> {
    // Tenancy scoping (ADR-0049): authenticate, then filter the list to what
    // the caller may see — global roles see everything; scoped callers see the
    // runs of orgs/projects their bindings grant Read on, and an issued API
    // token sees only those its own scope also covers. Untenanted runs (inline
    // dev submissions) are visible to global roles only.
    let caller = authenticate(&st, &headers, Action::Read).await?;
    let limit = q.limit.unwrap_or(DEFAULT_RUNS_LIMIT).min(MAX_RUNS_LIMIT);
    let mut runs = match q.org.as_deref() {
        Some("") => {
            return Err(ApiError::BadRequest(
                "`org` must name an org; omit it to list every org's runs".into(),
            ))
        }
        Some(org) => st.db.list_runs_for_org(org, limit).await?,
        None => st.db.list_runs(limit).await?,
    };
    if !caller.may_globally(Action::Read) {
        // Resolve each distinct tenant once, never per run.
        let mut allowed: std::collections::HashMap<(String, String), bool> =
            std::collections::HashMap::new();
        let mut visible = Vec::with_capacity(runs.len());
        for r in runs {
            let Some(tenant) = r.tenant.clone() else {
                continue;
            };
            let ok = match allowed.get(&tenant) {
                Some(ok) => *ok,
                None => {
                    let scope = scarab_identity::Scope::Project {
                        org: tenant.0.clone(),
                        name: tenant.1.clone(),
                    };
                    let ok = caller.may(&st, Action::Read, &scope).await?;
                    allowed.insert(tenant.clone(), ok);
                    ok
                }
            };
            if ok {
                visible.push(r);
            }
        }
        runs = visible;
    }
    Ok(Json(RunListResponse {
        runs: run_summaries(&st, runs).await?,
    }))
}

/// Current status of a run and its steps.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}",
    params(("id" = String, Path, description = "run id")),
    responses((status = 200, body = RunStatusResponse), (status = 404, description = "no such run"))
)]
async fn get_run(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<RunStatusResponse>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    let status = st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    let steps = st.db.steps_of_run(&run).await?;
    let params = st.db.run_params(&run).await?;
    let pipeline = st.db.run_pipeline(&run).await?;
    let trigger_title = st.db.run_trigger_title(&run).await?;
    let origin_pr_base = st.db.run_pr_base(&run).await?;
    let origin_pr_head = st.db.run_pr_head(&run).await?;
    let run_number = st.db.run_number(&run).await?;
    // The cold tier's TIME bound, stated rather than implied (ADR-0061 s5). Cheap
    // by construction: one row read plus arithmetic, no object-store round-trip —
    // the *promise* is a function of the run's lifecycle, and whether the bytes
    // happen to still be there is a separate (and more expensive) question the
    // rerun plan answers.
    let retention = st
        .db
        .run_snapshot_retention(&run)
        .await?
        .ok_or(ApiError::NotFound)?;
    let snapshot_retention = people::shown(
        st.identities.as_deref(),
        snapshot_retention_dto(&retention, st.snapshot_retention_days, st.clock.now().await),
    )
    .await;
    // Enrich each step with its sidecar services + shared-service opt-ins (ADR-
    // 0058) from the stored spec, so the FE can render sidecar nodes and `uses`
    // edges and address per-sidecar logs by index. A step with no stored spec
    // (e.g. a gate) carries empty vecs.
    // The run's journal, read once: the gate view and each attempt's end time
    // both come from it.
    let events = st.db.events(&run).await?;
    let mut gate_views = run_gate_view::step_gate_views(&st, &steps, &events).await;
    let run_origin::StepViews {
        views: mut origin_views,
        yanked: yanked_libraries,
        environment,
    } = run_origin::step_views(&st, &run, &steps).await?;
    let deploy_steps = st.db.deploy_steps_of_run(&run).await?;
    let environment = run_origin::run_environment(&st, &run, environment).await?;
    let attempt_ends = AttemptEnds::from_events(&events);
    let mut step_dtos = Vec::with_capacity(steps.len());
    for s in steps {
        let view = gate_views.remove(&s.step.0).unwrap_or_default();
        let origin_view = origin_views.remove(&s.step.0).unwrap_or_default();
        let deploy = deploy_steps.contains(&s.step);
        let (services, uses) = match st.db.step_spec(&run, &s.step).await? {
            Some(spec) => (
                spec.services
                    .iter()
                    .enumerate()
                    .map(|(index, svc)| StepServiceDto {
                        index,
                        image: svc.image.clone(),
                        ports: svc.ports.clone(),
                    })
                    .collect(),
                spec.uses.clone(),
            ),
            None => (Vec::new(), Vec::new()),
        };
        let attempt_list = s
            .attempts
            .iter()
            .map(|a| attempt_dto(a, attempt_ends.finished_at(&s.step.0, a)))
            .collect();
        step_dtos.push(StepStatusDto {
            key: s.key.unwrap_or_else(|| s.step.0.clone()),
            id: s.step.0,
            status: step_status_name(s.status).to_string(),
            attempts: s.attempts.len(),
            attempt_list,
            needs: s.needs.into_iter().map(|n| n.0).collect(),
            gate: s.gate_kind,
            gate_resolution: view.gate_resolution,
            services,
            uses,
            deploy,
            origin: origin_view.origin,
            plugin_gate: origin_view.plugin_gate,
            environment_approval_gate: origin_view.environment_approval_gate,
            approval_release_at: view.approval_release_at,
            gate_note: view.gate_note,
        });
    }
    Ok(Json(RunStatusResponse {
        id: run.0,
        status: run_status_name(status).to_string(),
        run_number,
        steps: step_dtos,
        params,
        pipeline,
        trigger_title,
        origin_pr_base,
        origin_pr_head,
        snapshot_retention,
        yanked_libraries,
        environment,
    }))
}

/// Server-Sent-Events tail of the run's append-only event log — the status
/// timeline: RunCreated, transitions, attempt start/finish.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/events",
    params(("id" = String, Path, description = "run id")),
    responses((status = 200, description = "SSE stream of the run's event log"))
)]
async fn get_events(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    // Each person by handle, whichever form the event stored (ADR-0080 §3).
    let events = people::shown(st.identities.as_deref(), st.db.events(&run).await?).await;
    let items: Vec<Result<Event, Infallible>> = events
        .into_iter()
        .map(|e| {
            Ok(Event::default()
                .json_data(&e)
                .unwrap_or_else(|_| Event::default().data("{}")))
        })
        .collect();
    Ok(Sse::new(stream::iter(items)))
}

/// Server-Sent-Events of step **log bodies**: replays every
/// committed chunk of every step and attempt (decompressed from the object
/// store, indexed by Postgres offsets) in batches of up to 256 KiB, then — while
/// the run is still going — polls the durable index for new chunks. A terminal
/// run yields the full log and closes. Events carry ids like the per-step
/// route, but this route takes no cursor and no tail.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/logs",
    params(("id" = String, Path, description = "run id")),
    responses((status = 200, description = "SSE stream of step log output (`data` events), with `event: marker` for each note the server stored with the log (data `{\"kind\",\"reason\"?,\"text\"}`, an id like a data event's)"))
)]
async fn get_logs(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Sse<BoxStream<'static, Result<Event, Infallible>>>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    let status = st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    // Attempt ids repeat across steps ("a1"), so a run-wide cursor would be
    // ambiguous: this route sends ids but always replays from the start.
    crate::log_stream::sse(
        &st,
        run,
        crate::log_stream::Scope::Run,
        crate::log_stream::Start::Full,
        !status.is_terminal(),
    )
    .await
}

/// The `?attempt=` scope for a per-step log stream. Absent = the whole step
/// (all attempts, in order — the default the fold header shows).
#[derive(Debug, Deserialize)]
struct StepLogsQuery {
    #[serde(default)]
    attempt: Option<String>,
    /// Restrict to one of the step's co-located sidecar services (ADR-0058), by
    /// its index in the step's authored `services:` — reads the `service-{index}`
    /// container's stream instead of the step's own main container. Combines with
    /// `attempt` (a sidecar shares the step's attempts). Absent = the step's log.
    #[serde(default)]
    sidecar: Option<usize>,
    /// Resume after this cursor (`<attempt_id>:<next_seq>`, an event's `id`).
    /// Absent = the `Last-Event-ID` header, else no cursor.
    #[serde(default)]
    from: Option<String>,
    /// Without a cursor, replay from the stored chunk that holds the byte
    /// this many bytes before the end: at least this many bytes, or the whole
    /// log (clamped to 1 B..64 MiB). Absent = everything.
    #[serde(default)]
    tail: Option<u64>,
}

/// SSE of ONE step's log bodies, the source for the run detail's
/// per-step fold. Same machinery as the run-wide `/logs`, scoped to the step —
/// and, with `?attempt=`, to a single attempt so a rerun's earlier (failed)
/// output can be read in isolation. Replays committed chunks in batches of up
/// to 256 KiB, each `data` event with `id: <attempt_id>:<next_seq>`; resumes
/// from `?from=` or `Last-Event-ID`; `?tail=` cuts the replay to the last bytes
/// after an `event: truncated` (`{"skipped_bytes","total_bytes"}`). Live-tails
/// only when the run is still going AND the latest attempt is in scope
/// (historical attempts are immutable). Read at the run's tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/logs",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        ("attempt" = Option<String>, Query, description = "restrict to one attempt id (default = all)"),
        ("sidecar" = Option<usize>, Query, description = "restrict to a sidecar service by its index in the step's services (default = the step's main container)"),
        ("from" = Option<String>, Query, description = "resume after this cursor (`<attempt_id>:<next_seq>`, an event id); default = the Last-Event-ID header"),
        ("tail" = Option<u64>, Query, description = "without a cursor, replay from the stored chunk that holds the byte this many bytes before the end: at least this many bytes, or the whole log (clamped to 1..67108864)")
    ),
    responses(
        (status = 200, description = "SSE stream of this step's log output (`data` events), with `event: marker` for each note the server stored with the log (data `{\"kind\",\"reason\"?,\"text\"}`, an id like a data event's)"),
        (status = 400, description = "malformed cursor, or a cursor naming an attempt outside the selection"),
        (status = 404, description = "no such run or step")
    )
)]
async fn get_step_logs(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
    Query(q): Query<StepLogsQuery>,
) -> Result<Sse<BoxStream<'static, Result<Event, Infallible>>>, ApiError> {
    let run = RunId(id);
    let step = StepId(step);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    let status = st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    let sr = st
        .db
        .steps_of_run(&run)
        .await?
        .into_iter()
        .find(|s| s.step == step)
        .ok_or(ApiError::NotFound)?;
    let cursor = crate::log_stream::cursor_from(q.from.as_deref(), &headers)?;

    let pinned = match &q.attempt {
        Some(a) => {
            let aid = scarab_engine::AttemptId(a.clone());
            if !sr.attempts.iter().any(|x| x.id == aid) {
                return Err(ApiError::NotFound);
            }
            Some(aid)
        }
        None => None,
    };

    // Sidecar logs (ADR-0058) are stored under a synthetic step id
    // (`{step}::service-{i}`) but keyed on the step's REAL attempt ids (a sidecar
    // shares the step's Pod + Attempt), so only the read key changes.
    let read_step = match q.sidecar {
        Some(i) => crate::logs::sidecar_stream_key(&step, i),
        None => step.clone(),
    };

    // Live-tail only if the run is going AND the latest attempt is in scope.
    let latest_in_scope = match (&pinned, sr.attempts.last()) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(p), Some(latest)) => &latest.id == p,
    };
    crate::log_stream::sse(
        &st,
        run,
        crate::log_stream::Scope::Step {
            step,
            read_step,
            pinned,
        },
        crate::log_stream::start_of(cursor, q.tail),
        !status.is_terminal() && latest_in_scope,
    )
    .await
}

/// The selector for a raw log download: the attempt id, default the Step's
/// latest attempt.
#[derive(Debug, Deserialize)]
struct RawLogsQuery {
    #[serde(default)]
    attempt: Option<String>,
    #[serde(default)]
    sidecar: Option<usize>,
    /// `none`: the stored output bytes only, no marker lines.
    #[serde(default)]
    markers: Option<String>,
}

/// Whether a raw download writes marker lines: yes, unless `?markers=none`.
/// Any other value is a 400.
fn raw_markers(q: Option<&str>) -> Result<bool, ApiError> {
    match q {
        None | Some("lines") => Ok(true),
        Some("none") => Ok(false),
        Some(other) => Err(ApiError::BadRequest(format!(
            "markers must be `none` or `lines`, not {other:?}"
        ))),
    }
}

/// The header a raw download carries: how many marker rows the stored log
/// has, whether or not their lines are in the body.
pub const LOG_MARKERS_HEADER: &str = "x-scarab-log-markers";

/// `s` cut to 64 characters, each one not an ASCII letter, digit, `-` or `_`
/// replaced by `_`: safe inside a quoted `Content-Disposition` filename.
fn ascii_filename_part(s: &str) -> String {
    s.chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The download filename for one try's raw log: ASCII from the run id and the
/// try number only (a step id is user-authored text).
fn raw_log_filename(run: &RunId, try_no: usize, sidecar: Option<usize>) -> String {
    let safe = ascii_filename_part(&run.0);
    match sidecar {
        Some(i) => format!("scarab-{safe}-try{try_no}-sidecar{i}.log"),
        None => format!("scarab-{safe}-try{try_no}.log"),
    }
}

/// The download filename for one shared service instance's raw log: the run
/// id and the service name with every character outside `[A-Za-z0-9_-]`
/// replaced, and the Take.
fn raw_service_log_filename(run: &RunId, service: &str, take: i64) -> String {
    format!(
        "scarab-{}-{}-take{take}.log",
        ascii_filename_part(&run.0),
        ascii_filename_part(service)
    )
}

/// One stored log stream as a plain-text attachment, streamed in row order
/// from the object store with the next bodies fetched ahead
/// ([`LogService::read_chunks`]). A marker row is written as
/// `\n[scarab] <text>\n` unless `markers` is false (`?markers=none`: the
/// stored output bytes exactly); the count of marker rows is in the
/// [`LOG_MARKERS_HEADER`] either way. Shared by the step and the service raw
/// routes.
async fn raw_log_response(
    st: &AppState,
    run: &RunId,
    read_step: &StepId,
    attempt: &scarab_engine::AttemptId,
    filename: &str,
    markers: bool,
) -> Result<Response, ApiError> {
    let index = st.logs.chunks(run, read_step, attempt).await?;
    let marker_count = index.iter().filter(|r| !r.is_output()).count();
    let index: Vec<_> = index
        .into_iter()
        .filter(|r| markers || r.is_output())
        .collect();
    let lines: Vec<Option<Vec<u8>>> = index
        .iter()
        .map(|r| (!r.is_output()).then(|| crate::logs::marker_line(r)))
        .collect();
    let mut bodies = st
        .logs
        .read_chunks(index)
        .zip(stream::iter(lines))
        .map(|(body, line)| match line {
            Some(line) => Ok(line),
            None => body,
        });
    // The first row is read before the response starts, so a missing body
    // is a 500 rather than a short download; a later one aborts the body.
    let first = bodies.next().await.transpose()?;
    let rest = bodies.map(|item| {
        item.map(Bytes::from)
            .map_err(|e| std::io::Error::other(e.to_string()))
    });
    let body = stream::iter(first.map(|b| Ok::<_, std::io::Error>(Bytes::from(b)))).chain(rest);
    Response::builder()
        .header(LOG_MARKERS_HEADER, marker_count.to_string())
        .header(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )
        .header(
            axum::http::header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )
        // The bytes are a step's or a service's output: a browser must not
        // sniff them into HTML or script.
        .header(axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(axum::body::Body::from_stream(body))
        // The headers are built here, not sent: a failure is the server's.
        .map_err(|e| ApiError::Db(DbError::Other(format!("raw log response: {e}"))))
}

/// One try's whole log as a plain-text download, streamed chunk by chunk from
/// the object store (no tail, no cut). `?sidecar=` reads that sidecar's log for
/// the same try. Same authz as the SSE route. Read at the run's tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/logs/raw",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        ("attempt" = Option<String>, Query, description = "the attempt id (for example `a1`, from `steps[].attempt_list[].id` of `GET /v1/runs/{id}`), not a number; default = the step's latest attempt"),
        ("sidecar" = Option<usize>, Query, description = "a sidecar service by its index in the step's services (default = the step's main container)"),
        ("markers" = Option<String>, Query, description = "`none`: the stored output bytes exactly, with no `[scarab] …` marker lines; default: marker rows are written as `[scarab] <text>` lines")
    ),
    responses(
        (status = 200, description = "the try's log as text/plain, sent as an attachment; the X-Scarab-Log-Markers header counts the log's marker rows", content_type = "text/plain"),
        (status = 400, description = "`markers` is not `none` or `lines`"),
        (status = 404, description = "no such run or step, the step has no attempt yet, or `attempt` is not one of the step's attempt ids (the message lists them)")
    )
)]
async fn get_step_logs_raw(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
    Query(q): Query<RawLogsQuery>,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let step = StepId(step);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    let sr = st
        .db
        .steps_of_run(&run)
        .await?
        .into_iter()
        .find(|s| s.step == step)
        .ok_or(ApiError::NotFound)?;
    let ids = || {
        sr.attempts
            .iter()
            .map(|a| a.id.0.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let try_no = match &q.attempt {
        None => {
            if sr.attempts.is_empty() {
                return Err(ApiError::NotFoundWith(
                    "the step has no attempt yet".to_string(),
                ));
            }
            sr.attempts.len()
        }
        Some(given) => sr
            .attempts
            .iter()
            .position(|a| a.id.0 == *given)
            .map(|i| i + 1)
            .ok_or_else(|| {
                ApiError::NotFoundWith(format!(
                    "no attempt `{given}`: `attempt` takes an attempt id (for example `a1`), \
                     not a number. This step's attempt ids: {}",
                    ids()
                ))
            })?,
    };
    let attempt = sr.attempts[try_no - 1].id.clone();
    let read_step = match q.sidecar {
        Some(i) => crate::logs::sidecar_stream_key(&step, i),
        None => step.clone(),
    };
    let filename = raw_log_filename(&run, try_no, q.sidecar);
    let markers = raw_markers(q.markers.as_deref())?;
    raw_log_response(&st, &run, &read_step, &attempt, &filename, markers).await
}

/// The shared services of a run's **current Take**, name-ordered —
/// each with its lifecycle status, for the run detail's Services panel beside the
/// DAG. A shared service is not a DAG node, so it is never folded into the step
/// list. Read at the run's tenant. Empty when the pipeline declares no shared
/// services.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/services",
    params(("id" = String, Path, description = "run id")),
    responses((status = 200, body = [ServiceStatusDto]), (status = 404, description = "no such run"))
)]
async fn get_services(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<ServiceStatusDto>>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    let services = st.db.run_services(&run).await?;
    // Surface the current Take's instances (a Rerun's prior Take is being torn
    // down); `run_services` folds every Take, so pick `max(take)`.
    let current = services.iter().map(|s| s.take).max();
    Ok(Json(
        services
            .iter()
            .filter(|s| Some(s.take) == current)
            .map(service_status_dto)
            .collect(),
    ))
}

/// The `?take=` scope for a shared-service log stream. Absent = the current Take.
#[derive(Debug, Deserialize)]
struct ServiceLogsQuery {
    #[serde(default)]
    take: Option<i64>,
    /// Resume after this cursor (`t<take>:<next_seq>`, an event's `id`).
    /// Absent = the `Last-Event-ID` header, else no cursor.
    #[serde(default)]
    from: Option<String>,
    /// Without a cursor, replay from the stored chunk that holds the byte
    /// this many bytes before the end.
    #[serde(default)]
    tail: Option<u64>,
}

/// SSE of ONE shared service's log output, the source for the
/// run detail's Services panel "logs" view. Best-effort, the SAME reliability
/// class and pipeline as step logs: replays committed chunks then
/// live-tails while the run is still going. `?take=` reads an older Take's
/// instance in isolation; absent = the current Take. Read at the run's tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/services/{service}/logs",
    params(
        ("id" = String, Path, description = "run id"),
        ("service" = String, Path, description = "declared service name"),
        ("take" = Option<i64>, Query, description = "restrict to one Take generation (default = current)"),
        ("from" = Option<String>, Query, description = "resume after this cursor (an event id); default = the Last-Event-ID header"),
        ("tail" = Option<u64>, Query, description = "without a cursor, replay from the stored chunk that holds the byte this many bytes before the end: at least this many bytes, or the whole log (clamped to 1..67108864)")
    ),
    responses(
        (status = 200, description = "SSE stream of this service's log output (`data` events), with `event: marker` for each note the server stored with the log (data `{\"kind\",\"reason\"?,\"text\"}`, an id like a data event's)"),
        (status = 400, description = "malformed cursor, or a cursor for another Take"),
        (status = 404, description = "no such run or service")
    )
)]
async fn get_service_logs(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, service)): Path<(String, String)>,
    Query(q): Query<ServiceLogsQuery>,
) -> Result<Sse<BoxStream<'static, Result<Event, Infallible>>>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    let status = st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    let services = st.db.run_services(&run).await?;
    let take = service_take(&services, &service, q.take)?;
    let (step, attempt) = crate::logs::service_stream_key(&service, take);
    let cursor = crate::log_stream::cursor_from(q.from.as_deref(), &headers)?;
    crate::log_stream::sse(
        &st,
        run,
        crate::log_stream::Scope::Fixed { step, attempt },
        crate::log_stream::start_of(cursor, q.tail),
        !status.is_terminal(),
    )
    .await
}

/// The `?take=` scope for a shared service's raw log. Absent = the current Take.
#[derive(Debug, Deserialize)]
struct ServiceRawLogsQuery {
    #[serde(default)]
    take: Option<i64>,
    /// `none`: the stored output bytes only, no marker lines.
    #[serde(default)]
    markers: Option<String>,
}

/// The shared service instance a log route reads: a requested Take, else the
/// current (`max`) one. 404 when the run declares no such service (or not at
/// that Take).
fn service_take(
    services: &[scarab_engine::RunService],
    service: &str,
    take: Option<i64>,
) -> Result<i64, ApiError> {
    let take = match take {
        Some(t) => t,
        None => services
            .iter()
            .filter(|s| s.name == service)
            .map(|s| s.take)
            .max()
            .ok_or(ApiError::NotFound)?,
    };
    if !services.iter().any(|s| s.name == service && s.take == take) {
        return Err(ApiError::NotFound);
    }
    Ok(take)
}

/// One shared service instance's whole log as a plain-text download, streamed
/// chunk by chunk from the object store (no tail, no cut), the counterpart of
/// the step raw route. `?take=` reads an older Take's instance; absent = the
/// current Take. Same authz as the SSE route. Read at the run's tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/services/{service}/logs/raw",
    params(
        ("id" = String, Path, description = "run id"),
        ("service" = String, Path, description = "declared service name"),
        ("take" = Option<i64>, Query, description = "restrict to one Take generation (default = current)"),
        ("markers" = Option<String>, Query, description = "`none`: the stored output bytes exactly, with no `[scarab] …` marker lines; default: marker rows are written as `[scarab] <text>` lines")
    ),
    responses(
        (status = 200, description = "the service's log as text/plain, sent as an attachment; the X-Scarab-Log-Markers header counts the log's marker rows", content_type = "text/plain"),
        (status = 400, description = "`markers` is not `none` or `lines`"),
        (status = 404, description = "no such run, or no such service (at that Take)")
    )
)]
async fn get_service_logs_raw(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, service)): Path<(String, String)>,
    Query(q): Query<ServiceRawLogsQuery>,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    let services = st.db.run_services(&run).await?;
    let take = service_take(&services, &service, q.take)?;
    let (step, attempt) = crate::logs::service_stream_key(&service, take);
    let filename = raw_service_log_filename(&run, &service, take);
    let markers = raw_markers(q.markers.as_deref())?;
    raw_log_response(&st, &run, &step, &attempt, &filename, markers).await
}

/// Map a rerun/retry outcome to the API's error space (the success half rides
/// through untouched — the POST handlers return the **executed plan** as their
/// `202` body, git-bug 4afaa3e). `404` for an unknown step; `409` when the
/// request conflicts with the step's state (ADR-0056 amendment: rerunning a step
/// whose dependency has not succeeded, or retrying a non-failed step). Generic
/// so the error mapping is never forked per handler.
fn rerun_outcome<T>(res: Result<T, RerunError>) -> Result<T, ApiError> {
    match res {
        Ok(v) => Ok(v),
        Err(RerunError::StepNotFound(_)) => Err(ApiError::NotFound),
        Err(e @ RerunError::DependencyNotSatisfied { .. }) => {
            Err(ApiError::Conflict(e.to_string()))
        }
        Err(e @ RerunError::NotFailed { .. }) => Err(ApiError::Conflict(e.to_string())),
        Err(
            e @ (RerunError::CreationUnfinished
            | RerunError::Replaced(_)
            | RerunError::WhenExcluded(_)),
        ) => Err(ApiError::Conflict(e.to_string())),
        // Gate-approval-only variants (never produced by rerun/retry); mapped to
        // 409 for exhaustiveness.
        Err(
            e @ (RerunError::NotAManualGate(_)
            | RerunError::GateNotPending { .. }
            | RerunError::GateNotReached { .. }
            | RerunError::NotARejectableGate(_)),
        ) => Err(ApiError::Conflict(e.to_string())),
        Err(RerunError::Db(e)) => Err(ApiError::Db(e)),
    }
}

/// Rerun a step and its transitive descendants (smart invalidation) —
/// **forks a new Take**. The target and every step depending on it are
/// re-armed and re-run in dependency order; siblings and ancestors are left
/// as-is. Rejected `409` if the target's dependencies have not all succeeded (it
/// could not run).
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/steps/{step}/rerun",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded")
    ),
    responses(
        (status = 202, description = "rerun accepted — the body is the EXECUTED plan", body = RerunPlanResponse),
        (status = 404, description = "no such run or step"),
        (status = 409, description = "target's dependencies have not succeeded, or the run's creation failed")
    )
)]
async fn rerun_step(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
) -> Result<(StatusCode, Json<RerunPlanResponse>), ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    // Bind the principal (ADR-0056): a rerun is a Take boundary and the
    // event it emits carries WHO pressed it — the same attribution pattern as
    // gate approval — and how the request arrived (ADR-0086 §6).
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, scope.as_ref()).await?;
    let via = caller.delegation_trail();
    let oracle = snapshot_oracle(&st);
    // The EXECUTED plan comes back as the body (git-bug 4afaa3e): the preview →
    // confirm window is a real TOCTOU (a snapshot can expire between the two),
    // and returning what actually happened lets the UI disclose a divergence
    // instead of silently showing a stale scope.
    let plan = rerun_outcome(
        scarab_engine::rerun_step_widened(
            &*st.db,
            &*st.clock,
            oracle.as_deref(),
            &run,
            &StepId(step),
            Some(caller.principal.subject),
            via,
        )
        .await,
    )?;
    Ok((StatusCode::ACCEPTED, Json(plan_response(plan))))
}

/// The ADR-0061 s5 snapshot-availability oracle, when this deployment has a
/// workspace CAS wired. `None` (the local executor, which snapshots nothing)
/// means no presence check and therefore no widening — the pre-0061 behaviour,
/// which is correct there because there are no snapshots to expire.
///
/// Answers over `widening_cas` when one is wired (git-bug 4afaa3e amendment F1:
/// the handle whose warm-leg errors propagate, so a Depot outage reaches
/// `CasSnapshots`' transient-error guard as an ERROR — assumed present — and is
/// never laundered into a definitive cold-leg NotFound, i.e. "expired").
fn snapshot_oracle(st: &AppState) -> Option<Box<dyn scarab_engine::WorkspaceSnapshots>> {
    st.widening_cas
        .clone()
        .or_else(|| st.workspace_cas.clone())
        .map(|cas| {
            Box::new(retention::CasSnapshots(cas)) as Box<dyn scarab_engine::WorkspaceSnapshots>
        })
}

/// Retry a **Failed** step — another Attempt **in the
/// current Take** (no fork). Re-arms the target and its dependent cascade;
/// rejected `409` if the step is not Failed (use rerun instead).
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/steps/{step}/retry",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded")
    ),
    responses(
        (status = 202, description = "retry accepted — the body is the EXECUTED plan", body = RerunPlanResponse),
        (status = 404, description = "no such run or step"),
        (status = 409, description = "step is not failed, or the run's creation failed")
    )
)]
async fn retry_step(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
) -> Result<(StatusCode, Json<RerunPlanResponse>), ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, scope.as_ref()).await?;
    let via = caller.delegation_trail();
    let oracle = snapshot_oracle(&st);
    let plan = rerun_outcome(
        scarab_engine::retry_step_widened(
            &*st.db,
            &*st.clock,
            oracle.as_deref(),
            &run,
            &StepId(step),
            Some(caller.principal.subject),
            via,
        )
        .await,
    )?;
    Ok((StatusCode::ACCEPTED, Json(plan_response(plan))))
}

/// `GET …/steps/{step}/rerun-plan` body: what a rerun/retry of this step would
/// actually execute — **before** the user confirms it (smart never means
/// mysterious).
///
/// A read-only dry run. The interesting case is a widened one: a Run reopened
/// after its Workspace Snapshots expired cannot rerun just the step you pointed
/// at, because the inputs that step consumes no longer exist — so the scope
/// expands upstream to regenerate them, in the limit back to `clone`. That is a
/// bigger action than the button implies, so it has to be visible first.
#[derive(Debug, Serialize, ToSchema)]
pub struct RerunPlanResponse {
    /// The step the plan is for.
    pub target: String,
    /// Every step that would re-execute, sorted — the invalidation set after any
    /// widening.
    pub invalidated: Vec<String>,
    /// The subset of `invalidated` present only because a Workspace Snapshot
    /// expired: upstream steps dragged in to regenerate data. Empty on an
    /// ordinary rerun.
    pub widened: Vec<String>,
    /// The steps the rerun effectively **starts from** (no dependency inside the
    /// set). `[target]` on an ordinary rerun; on a widened one this is the phrase
    /// the affordance says out loud — "this re-runs from *clone*".
    pub starts_from: Vec<String>,
    /// Each expired input that caused the widening: the consuming step, the step
    /// that produced the missing snapshot, and its CAS root.
    pub expired_inputs: Vec<ExpiredInputDto>,
    /// The same set as `invalidated`, **execution-ordered** and carrying each
    /// member's WHY (git-bug 4afaa3e) — computed by the engine, identically for
    /// this preview and for the plan a POST rerun/retry executes and returns.
    pub steps: Vec<PlannedStepDto>,
}

/// Why a step is in a rerun plan (git-bug 4afaa3e).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanReasonDto {
    /// The step the human pointed at — always re-runs.
    Target,
    /// A transitive descendant of the target (ADR-0027 smart invalidation).
    Cascade,
    /// Dragged in upstream: its output Workspace Snapshot is gone (ADR-0061 s5).
    Regenerate,
    /// A descendant of a regenerate root the target's cascade did not contain.
    RegenerateCascade,
    /// A Rerun in a Run of fork code (ADR-0086 §9): the released Fork Run
    /// approval gate, which waits for a release again, or a Step between it
    /// and the target. A Retry leaves these out.
    ForkRunApproval,
}

/// One member of a rerun plan, with its WHY (git-bug 4afaa3e).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PlannedStepDto {
    /// The step that re-runs (a gate re-arms and pauses instead of running).
    pub step: String,
    /// Why it is in the set.
    pub reason: PlanReasonDto,
    /// The in-set step this one is here because of: the cascade parent
    /// (minimum in-set need by id, deterministic) or, for `regenerate`, the
    /// consumer whose expired input dragged it in. Absent only on the target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub because_of: Option<String>,
    /// A gate: the rerun pauses for approval here — the plan never
    /// claims a gate will run.
    pub is_gate: bool,
}

/// The one `RerunPlan → RerunPlanResponse` mapping — shared by the GET preview
/// and both POST bodies, so a shape drift between them is unrepresentable.
fn plan_response(plan: scarab_engine::RerunPlan) -> RerunPlanResponse {
    RerunPlanResponse {
        target: plan.target.0,
        invalidated: plan.invalidated.into_iter().map(|s| s.0).collect(),
        widened: plan.widened.into_iter().map(|s| s.0).collect(),
        starts_from: plan.starts_from.into_iter().map(|s| s.0).collect(),
        expired_inputs: plan
            .expired
            .into_iter()
            .map(|e| ExpiredInputDto {
                consumer: e.consumer.0,
                produced_by: e.produced_by.0,
                root: e.root,
            })
            .collect(),
        steps: plan
            .steps
            .into_iter()
            .map(|s| PlannedStepDto {
                step: s.step.0,
                reason: match s.reason {
                    scarab_engine::PlanReason::Target => PlanReasonDto::Target,
                    scarab_engine::PlanReason::Cascade => PlanReasonDto::Cascade,
                    scarab_engine::PlanReason::Regenerate => PlanReasonDto::Regenerate,
                    scarab_engine::PlanReason::RegenerateCascade => {
                        PlanReasonDto::RegenerateCascade
                    }
                    scarab_engine::PlanReason::ForkRunApproval => PlanReasonDto::ForkRunApproval,
                },
                because_of: s.because_of.map(|b| b.0),
                is_gate: s.is_gate,
            })
            .collect(),
    }
}

/// One expired Workspace Snapshot behind a widened rerun.
#[derive(Debug, Serialize, ToSchema)]
pub struct ExpiredInputDto {
    /// The step whose input workspace is incomplete.
    pub consumer: String,
    /// The upstream step that produced the missing snapshot.
    pub produced_by: String,
    /// The CAS merkle root the store no longer holds.
    pub root: String,
}

/// Preview a rerun/retry of a step: the resolved scope, and whether expired
/// Workspace Snapshots widened it.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/rerun-plan",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded")
    ),
    responses(
        (status = 200, body = RerunPlanResponse),
        (status = 404, description = "no such run or step")
    )
)]
async fn rerun_plan(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
) -> Result<Json<RerunPlanResponse>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    // A preview mutates nothing, so Read is the right authority — the same
    // principal who can see the run can see what reruning it would cost.
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    let oracle = snapshot_oracle(&st);
    let plan = scarab_engine::plan_rerun(&*st.db, oracle.as_deref(), &run, &StepId(step))
        .await
        .map_err(|e| match e {
            RerunError::StepNotFound(_) => ApiError::NotFound,
            RerunError::Db(e) => ApiError::Db(e),
            other => ApiError::Conflict(other.to_string()),
        })?;
    Ok(Json(plan_response(plan)))
}

/// **Pin** this run's Workspace Snapshots: keep them past the cold
/// tier's retention TTL, so an investigation is not raced by the GC sweeper.
///
/// The pin acts on the cold tier's **time** bound only. It says nothing about the
/// warm workspace service, which is bounded by space and evicts least-recently-
/// used by design — a warm miss is slower, never wrong, so there is nothing there
/// to protect. Idempotent; recorded with who pinned it and when.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/snapshots-pin",
    params(("id" = String, Path, description = "run id")),
    responses(
        (status = 200, body = SnapshotRetentionDto, description = "pinned"),
        (status = 404, description = "no such run")
    )
)]
async fn pin_run_snapshots(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<SnapshotRetentionDto>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, scope.as_ref()).await?;
    let via = caller.delegation_trail();
    if !scarab_engine::pin_run_snapshots(
        &*st.db,
        &*st.clock,
        &run,
        Some(caller.principal.subject),
        via,
    )
    .await?
    {
        return Err(ApiError::NotFound);
    }
    current_snapshot_retention(&st, &run).await
}

/// Release the [pin](pin_run_snapshots), returning this run's Workspace Snapshots
/// to the ordinary retention window. Idempotent.
#[utoipa::path(
    delete,
    path = "/v1/runs/{id}/snapshots-pin",
    params(("id" = String, Path, description = "run id")),
    responses(
        (status = 200, body = SnapshotRetentionDto, description = "pin released"),
        (status = 404, description = "no such run")
    )
)]
async fn unpin_run_snapshots(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<SnapshotRetentionDto>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, scope.as_ref()).await?;
    let via = caller.delegation_trail();
    if !scarab_engine::unpin_run_snapshots(
        &*st.db,
        &*st.clock,
        &run,
        Some(caller.principal.subject),
        via,
    )
    .await?
    {
        return Err(ApiError::NotFound);
    }
    current_snapshot_retention(&st, &run).await
}

/// Re-read and project one run's retention promise — what both pin endpoints
/// return, so a client never has to re-fetch the whole run to see the effect.
async fn current_snapshot_retention(
    st: &AppState,
    run: &RunId,
) -> Result<Json<SnapshotRetentionDto>, ApiError> {
    let r = st
        .db
        .run_snapshot_retention(run)
        .await?
        .ok_or(ApiError::NotFound)?;
    let dto = snapshot_retention_dto(&r, st.snapshot_retention_days, st.clock.now().await);
    Ok(Json(people::shown(st.identities.as_deref(), dto).await))
}

/// Cancel a run: drive its non-terminal steps and the run to
/// `Cancelled` durably and enqueue the Pod-teardown intent the driver
/// executes (SIGTERM + grace via the backend). Idempotent — cancelling a
/// terminal run is a 409; an unknown run is a 404.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/cancel",
    params(("id" = String, Path, description = "run id")),
    responses(
        (status = 202, description = "cancellation recorded; Pods tear down asynchronously"),
        (status = 404, description = "no such run"),
        (status = 409, description = "run already terminal")
    )
)]
async fn cancel_run(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, scope.as_ref()).await?;
    let via = caller.delegation_trail();
    let Some(status) = st.db.run_status(&run).await? else {
        return Err(ApiError::NotFound);
    };
    match scarab_engine::cancel_run_request(
        &*st.db,
        &*st.clock,
        &run,
        Some(caller.principal.subject),
        via,
    )
    .await
    {
        Ok(true) => Ok(StatusCode::ACCEPTED),
        Ok(false) => {
            // Known run, nothing to cancel: already terminal.
            let _ = status;
            Ok(StatusCode::CONFLICT)
        }
        Err(e) => Err(ApiError::BadRequest(e.to_string())),
    }
}

/// One registered project (governed repo) in the repos list.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProjectDto {
    pub org: String,
    pub project: String,
    /// The forge coordinate backing it (1:1 in v1).
    pub owner: String,
    pub name: String,
    /// The forge WEB base for this repo (e.g. `https://github.com/owner/name`) —
    /// what the UI appends `/commit/<sha>` or `/pull/<n>` to for deep links.
    /// Derived from the connection's kind + base_url (the stored base is the API
    /// host, which differs from the web host on GitHub).
    pub repo_url: String,
    /// The forge connection it is bound through: the `{id}` of
    /// `/v1/connections/{id}/…`, and the row of `GET /v1/connections` that
    /// says whether it is managed by configuration.
    pub connection_id: String,
    /// Epoch millis of the project's most recent run, or `null` if it has never
    /// run — the dashboard's recency signal. The domain carries no
    /// push/created_at yet, so never-run repos have no ordering key here.
    pub last_run_at: Option<i64>,
    /// Unix-ms since when its forge connection has not reached it (the
    /// GitHub App's installation stopped covering it), or `null`. The
    /// Project is kept; its events are ignored and no run can start until
    /// the forge covers it again or an admin disables it.
    pub unreachable_since: Option<i64>,
}

/// The authenticated principal — powers the UI's identity menu.
#[derive(Debug, Serialize, ToSchema)]
pub struct MeResponse {
    /// The Principal's id: stable, random, never shown as a name.
    pub subject: String,
    /// The same id, under the name every person response uses.
    pub id: String,
    /// The Principal's handle (`github:alice`): what people read and type.
    pub handle: String,
    /// Human display name, when the identity provides one.
    pub display_name: Option<String>,
    /// The principal's Scarab-native roles (e.g. `["Owner"]`).
    pub roles: Vec<String>,
    /// May this principal administer org-level settings? The gate on
    /// the global Settings area — the UI hides the nav entry when false, since
    /// nothing there is actionable or informative without `Administer`.
    ///
    /// True for a globally-`Administer` role, or an `Admin`+ binding on the Org
    /// scope of any org the caller can see. Deliberately *not* implied by a
    /// Project-scoped `Administer`: administering one repo does not grant the
    /// org's secrets or its forge connections (Org inherits down, never
    /// up).
    pub can_administer: bool,
    /// The orgs this principal may administer, for the Settings area to act on.
    /// One entry in practice (single implicit Org) — a list because
    /// `Org` remains the model's real inheritance root, not a collapsed
    /// constant. Empty on a fresh install: an org only exists once a Project is
    /// bound to it, so `can_administer` can be true with nothing to administer
    /// yet.
    pub admin_orgs: Vec<String>,
    /// Does the caller hold a global `Administer` role? Only such a caller
    /// may add the first connection of an Org that does not exist yet, or
    /// act on an unassigned connection (git-bug 19b0a45). Always `false` for
    /// an API token.
    pub global_admin: bool,
    /// The orgs this principal may mint a personal API token in, sorted: every
    /// org where they hold a role binding (org or project), and every org for
    /// a bootstrap owner. The mint still checks the role in the exact scope.
    /// Always empty for an API token, which may not mint.
    pub token_mint_orgs: Vec<String>,
    /// The provider accounts this Principal can sign in with.
    /// Empty when no identity store is wired (dev).
    pub identities: Vec<PrincipalIdentityDto>,
}

/// Return the current authenticated principal. In dev (auth disabled) this is
/// the synthetic Owner.
#[utoipa::path(
    get,
    path = "/v1/me",
    responses(
        (status = 200, body = MeResponse),
        (status = 401, description = "not authenticated")
    )
)]
async fn me(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<MeResponse>, ApiError> {
    let caller = authenticate(&st, &headers, Action::Read).await?;
    let admin_orgs = administrable_orgs(&st, &caller).await?;
    let global_admin = caller.may_globally(Action::Administer);
    let can_administer = global_admin || !admin_orgs.is_empty();
    let token_mint_orgs = token_mint_orgs(&st, &caller).await;
    let identities = match st.identities.as_ref() {
        Some(store) => store
            .identities_of(&caller.principal.subject)
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?
            .into_iter()
            .map(|i| PrincipalIdentityDto {
                provider: i.provider,
                handle: i.handle,
            })
            .collect(),
        None => Vec::new(),
    };
    // `roles` stays the caller's GLOBAL roles, which for a token caller is the
    // owner's C1 bootstrap and nothing else — so an API token never reports an
    // administrable org it could not actually act on.
    Ok(Json(MeResponse {
        id: caller.principal.subject.clone(),
        handle: caller.principal.handle().to_string(),
        subject: caller.principal.subject,
        display_name: caller.principal.display_name,
        roles: caller
            .principal
            .roles
            .iter()
            .map(|r| format!("{r:?}"))
            .collect(),
        can_administer,
        admin_orgs,
        global_admin,
        token_mint_orgs,
        identities,
    }))
}

/// The orgs `caller` may mint a personal API token in (see
/// [`MeResponse::token_mint_orgs`]): the same sources the mint bounds a
/// grant by, so the picker offers no org the mint refuses outright. A store
/// failure only leaves the list shorter.
async fn token_mint_orgs(st: &AppState, caller: &Caller) -> Vec<String> {
    if caller.grant.is_some() {
        return Vec::new();
    }
    let subject = &caller.principal.subject;
    let mut orgs = match st.rbac.as_ref() {
        Some(rbac) => rbac.orgs_of(subject).await.unwrap_or_default(),
        None => Vec::new(),
    };
    if !token_owner_roles(st, subject).await.is_empty() {
        if let Some(connections) = st.connections.as_ref() {
            orgs.extend(connections.list_orgs().await.unwrap_or_default());
        }
    }
    orgs.retain(|o| !o.is_empty());
    orgs.sort();
    orgs.dedup();
    orgs
}

/// The orgs `principal` may administer (ADR-0060), sorted and deduplicated.
///
/// The candidate set is the Org record (git-bug 19b0a45): the registry's
/// [`list_orgs`](scarab_forge::ForgeConnectionStore::list_orgs). A
/// globally-`Administer` role takes all of them; anyone else needs an
/// `Admin`+ binding on that specific `Scope::Org` (an API token: one its
/// scope covers).
async fn administrable_orgs(st: &AppState, caller: &Caller) -> Result<Vec<String>, ApiError> {
    let Some(connections) = st.connections.as_ref() else {
        return Ok(Vec::new()); // no registry wired (dev): no orgs exist yet
    };
    let orgs = connections
        .list_orgs()
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    if caller.may_globally(Action::Administer) {
        return Ok(orgs);
    }
    let mut allowed = Vec::new();
    for org in orgs {
        let scope = scarab_identity::Scope::Org(org.clone());
        if caller.may(st, Action::Administer, &scope).await? {
            allowed.push(org);
        }
    }
    Ok(allowed)
}

/// The forge WEB (html) base for a repo — what the UI appends `/commit/<sha>`
/// or `/pull/<n>` to. The connection's stored `base_url` is the API base, which
/// on GitHub differs from the web host (`api.github.com` vs `github.com`; a GHES
/// host carries an `/api/v3` suffix). Forgejo's `base_url` is already the web
/// host (its API lives under `/api/v1`).
fn web_repo_url(kind: scarab_forge::ForgeKind, base_url: &str, owner: &str, name: &str) -> String {
    format!("{}/{owner}/{name}", forge_web_host(kind, base_url))
}

/// The forge's **web** host derived from a connection's API `base_url` — what a
/// deep link out of the UI is built on (a repo page, or a GitHub App's
/// installation settings).
fn forge_web_host(kind: scarab_forge::ForgeKind, base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    match kind {
        scarab_forge::ForgeKind::GitHub => {
            if base.contains("api.github.com") {
                "https://github.com".to_string()
            } else {
                base.strip_suffix("/api/v3").unwrap_or(base).to_string()
            }
        }
        scarab_forge::ForgeKind::Forgejo => base.to_string(),
    }
}

/// List the registered projects (what the dashboard's
/// repo cards render). Scoped: global roles see all; otherwise only orgs/
/// projects the caller's bindings grant Read on.
#[utoipa::path(
    get,
    path = "/v1/repos",
    responses((status = 200, body = [ProjectDto]))
)]
async fn list_projects(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ProjectDto>>, ApiError> {
    let caller = authenticate(&st, &headers, Action::Read).await?;
    let Some(connections) = st.connections.as_ref() else {
        return Ok(Json(Vec::new())); // no registry wired (dev): empty, honest
    };
    let conns = connections
        .list_connections()
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let mut out = Vec::new();
    for conn in conns {
        let repos = connections
            .repos_of(&conn.id)
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
        for repo in repos {
            let Some(resolved) = connections
                .resolve(&repo)
                .await
                .map_err(|e| ApiError::BadRequest(e.to_string()))?
            else {
                continue;
            };
            // Tenancy (ADR-0049): scoped callers see only their projects, and
            // an issued API token only those its own scope covers.
            if !caller.may_globally(Action::Read) {
                let scope = scarab_identity::Scope::Project {
                    org: resolved.org.clone(),
                    name: resolved.project.clone(),
                };
                if !caller.may(&st, Action::Read, &scope).await? {
                    continue;
                }
            }
            // Recency signal (ADR-0046): the tenant's most recent run, if any.
            let last_run_at = st
                .db
                .list_runs_for_tenant(&resolved.org, &resolved.project, &Default::default(), 1)
                .await?
                .first()
                .map(|r| r.created_at.0);
            let repo_url = web_repo_url(
                resolved.connection.kind,
                &resolved.connection.base_url,
                &repo.owner,
                &repo.name,
            );
            out.push(ProjectDto {
                org: resolved.org,
                project: resolved.project,
                owner: repo.owner,
                name: repo.name,
                repo_url,
                connection_id: resolved.connection.id,
                last_run_at,
                unreachable_since: resolved.unreachable_since,
            });
        }
    }
    // Most-recently-active first; never-run repos fall back to (org, project)
    // alphabetical (no push/created_at exists in the domain yet).
    out.sort_by(|a, b| {
        b.last_run_at
            .cmp(&a.last_run_at)
            .then_with(|| (&a.org, &a.project).cmp(&(&b.org, &b.project)))
    });
    Ok(Json(out))
}

/// A repo's most recent runs, newest first — the dashboard's per-repo
/// history and pass/fail chart source. Scoped to the repo's tenant.
#[utoipa::path(
    get,
    path = "/v1/repos/{org}/{repo}/runs",
    params(
        ("org" = String, Path, description = "org slug"),
        ("repo" = String, Path, description = "project (repo) name"),
        ("limit" = Option<u32>, Query, description = "max runs (default 50, capped 200)"),
        ("environment" = Option<String>, Query, description = "only runs governed by this Environment; applied before `limit`; must not be empty"),
        ("deploy" = Option<bool>, Query, description = "true: only deploy Runs (pipeline or a Step marked `deploy: true`); false: only the rest; applied before `limit`")
    ),
    responses(
        (status = 200, body = RunListResponse),
        (status = 400, description = "`environment` present but empty, or `deploy` not a boolean")
    )
)]
async fn list_repo_runs(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    Query(q): Query<ListRepoRunsQuery>,
) -> Result<Json<RunListResponse>, ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    if q.environment.as_deref() == Some("") {
        return Err(ApiError::BadRequest(
            "`environment` must name an Environment; omit it to list every run".into(),
        ));
    }
    let limit = q.limit.unwrap_or(DEFAULT_RUNS_LIMIT).min(MAX_RUNS_LIMIT);
    let filter = scarab_engine::RunListFilter {
        environment: q.environment,
        deploy: q.deploy,
    };
    let runs = st
        .db
        .list_runs_for_tenant(&org, &repo, &filter, limit)
        .await?;
    Ok(Json(RunListResponse {
        runs: run_summaries(&st, runs).await?,
    }))
}

/// One artifact **version** in a run's list (immutable per attempt).
/// `step`/`attempt` are the publishing provenance (empty strings on rows
/// written before attempts were recorded); `succeeded` is that attempt's verdict;
/// `of_record` marks the version the bare name-addressed download resolves
/// to — the latest successful version of that name.
#[derive(Debug, Serialize, ToSchema)]
pub struct ArtifactDto {
    pub name: String,
    pub size: u64,
    pub content_type: String,
    pub step: String,
    pub attempt: String,
    pub succeeded: bool,
    pub of_record: bool,
}

/// The of-record version per name (ADR-0056): the latest **successful**
/// version — a consumer fetching by bare name must never silently receive a
/// failed attempt's partial file. `artifacts_of_run` returns rows
/// name-then-created_at ordered, so the last successful row per name wins.
fn of_record_index(
    artifacts: &[scarab_engine::ArtifactRecord],
) -> std::collections::HashMap<String, usize> {
    let mut idx = std::collections::HashMap::new();
    for (i, a) in artifacts.iter().enumerate() {
        if a.succeeded {
            idx.insert(a.meta.name.clone(), i);
        }
    }
    idx
}

/// List a run's artifact versions. Read at the run's tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/artifacts",
    params(("id" = String, Path, description = "run id")),
    responses((status = 200, body = [ArtifactDto]), (status = 404, description = "no such run"))
)]
async fn list_artifacts(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<ArtifactDto>>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    let artifacts = st.db.artifacts_of_run(&run).await?;
    let of_record = of_record_index(&artifacts);
    Ok(Json(
        artifacts
            .iter()
            .enumerate()
            .map(|(i, a)| ArtifactDto {
                name: a.meta.name.clone(),
                size: a.meta.size,
                content_type: a.meta.content_type.clone(),
                step: a.step.0.clone(),
                attempt: a.attempt.0.clone(),
                succeeded: a.succeeded,
                of_record: of_record.get(&a.meta.name) == Some(&i),
            })
            .collect(),
    ))
}

/// Version selector for an artifact download (ADR-0056): omitted → the
/// of-record resolution (latest successful version); `step`+`attempt` → that
/// exact version (how a Take view reads a shadowed or failed-attempt file).
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ArtifactVersionQuery {
    pub step: Option<String>,
    pub attempt: Option<String>,
}

/// Download one artifact's bytes. Streams through the server (a
/// presigned-URL fast path can replace this when the store backend supports
/// signing). Read at the run's tenant; immutable content. The bare name
/// resolves to the latest SUCCESSFUL version; `?step=&attempt=`
/// pins an exact version.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/artifacts/{name}",
    params(
        ("id" = String, Path, description = "run id"),
        ("name" = String, Path, description = "artifact name (may contain slashes)"),
        ArtifactVersionQuery
    ),
    responses((status = 200, description = "the artifact bytes"), (status = 404, description = "no such artifact"))
)]
async fn download_artifact(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, name)): Path<(String, String)>,
    Query(version): Query<ArtifactVersionQuery>,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    let store = st.artifact_store.as_ref().ok_or(ApiError::NotFound)?;
    let artifacts = st.db.artifacts_of_run(&run).await?;
    let artifact = match (&version.step, &version.attempt) {
        (Some(step), Some(attempt)) => artifacts
            .iter()
            .find(|a| a.meta.name == name && a.step.0 == *step && a.attempt.0 == *attempt),
        _ => of_record_index(&artifacts)
            .get(&name)
            .map(|&i| &artifacts[i]),
    }
    .ok_or(ApiError::NotFound)?;
    let bytes = store
        .get(&artifact.meta.object_key)
        .await
        .map_err(|_| ApiError::NotFound)?;
    let content_type = artifact.meta.content_type.clone();
    let mut resp = bytes.into_response();
    if let Ok(v) = axum::http::HeaderValue::from_str(&content_type) {
        resp.headers_mut()
            .insert(axum::http::header::CONTENT_TYPE, v);
    }
    Ok(resp)
}

/// One named result a step published — the `${{ outputs.<step>.<name> }}`
/// values, exposed read-only for the run detail Inspector. `type_name` is a
/// coarse JSON kind (string/number/bool/object/array/null) so the UI can badge it
/// without re-deriving.
#[derive(Debug, Serialize, ToSchema)]
pub struct StepResultDto {
    pub name: String,
    #[schema(value_type = Object)]
    pub value: serde_json::Value,
    pub type_name: String,
}

/// The coarse JSON kind of a result value, for the UI badge.
fn json_type_name(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// The `?attempt=` selector shared by the attempt-scoped evidence reads
/// (ADR-0056): omitted → the step's latest evidence; present → that attempt's
/// immutable copy.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AttemptQuery {
    pub attempt: Option<String>,
}

/// A step's named results. The read side of the results-ingest
/// write path (`POST …/steps/{step}/results`): the Inspector's Results tab,
/// and the source the Outputs view derives from. Bare = latest evidence;
/// `?attempt=` = that attempt's immutable copy. Read at the run's
/// tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/results",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        AttemptQuery
    ),
    responses((status = 200, body = [StepResultDto]), (status = 404, description = "no such run or step"))
)]
async fn get_step_results(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
    Query(q): Query<AttemptQuery>,
) -> Result<Json<Vec<StepResultDto>>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    let step = StepId(step);
    // A `{step}` that names no step of the run (an unknown key, another
    // run's key, an unknown id) is a 404, not an empty list.
    if st.db.step_key(&run, &step).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    // `?attempt=` scopes to one attempt's immutable evidence (ADR-0056) — how
    // a Take view reads a superseded attempt; bare reads the latest evidence.
    let results = match q.attempt {
        Some(a) => st.db.attempt_results(&run, &step, &AttemptId(a)).await?,
        None => st.db.step_results(&run, &step).await?,
    };
    Ok(Json(
        results
            .into_iter()
            .map(|(name, value)| StepResultDto {
                type_name: json_type_name(&value).to_string(),
                name,
                value,
            })
            .collect(),
    ))
}

/// What an attempt consumed: the map `upstream step id → attempt
/// id` stamped at its launch — the durable answer to "which generation of
/// `build` did `test` actually build on?" after a mid-run restart leaves the
/// run a patchwork of attempt generations. `attempt` names the attempt the
/// map belongs to; empty map = nothing recorded (no upstream evidence, or a
/// attempt from before consumption was recorded).
#[derive(Debug, Serialize, ToSchema)]
pub struct ConsumedDto {
    pub attempt: String,
    pub consumed: std::collections::BTreeMap<String, String>,
}

/// An attempt's consumption map. Bare = the attempt behind the
/// step's current evidence; `?attempt=` = that attempt. Read at the run's
/// tenant. Fetched lazily by the step pane's Outputs tab — deliberately NOT
/// part of the polled run-status DTO.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/consumed",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        AttemptQuery
    ),
    responses((status = 200, body = ConsumedDto), (status = 404, description = "no such run or no attempt"))
)]
async fn get_attempt_consumed(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
    Query(q): Query<AttemptQuery>,
) -> Result<Json<ConsumedDto>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    let step = StepId(step);
    let attempt = match q.attempt {
        Some(a) => AttemptId(a),
        None => st
            .db
            .step_evidence_attempt(&run, &step)
            .await?
            .ok_or(ApiError::NotFound)?,
    };
    let consumed = st.db.attempt_consumed(&run, &step, &attempt).await?;
    Ok(Json(ConsumedDto {
        attempt: attempt.0,
        consumed,
    }))
}

/// One entry in a workspace directory listing — the merkle-tree children under a
/// step's output snapshot.
#[derive(Debug, Serialize, ToSchema)]
pub struct WorkspaceEntryDto {
    pub name: String,
    /// `"dir"` (a sub-tree), `"file"` (a blob), or `"symlink"` (a blob whose
    /// content is the link target path, marked by the symlink file-type bits in
    /// the entry mode — the CAS keeps git's representation).
    pub kind: String,
    /// The link target path — present only when `kind` is `"symlink"`. The
    /// target is reported verbatim from the snapshot; it may point outside the
    /// snapshot or at nothing (a dangling link).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// A directory listing within a step's output workspace snapshot.
#[derive(Debug, Serialize, ToSchema)]
pub struct WorkspaceListing {
    /// The path listed (empty string = snapshot root).
    pub path: String,
    /// `false` when the step produced no snapshot (e.g. a still-running step, a
    /// gate, or the local executor which doesn't snapshot). `entries` is empty.
    pub available: bool,
    pub entries: Vec<WorkspaceEntryDto>,
}

/// The `?path=` sub-path within a step's workspace snapshot (default = root),
/// plus the `?attempt=` evidence selector (ADR-0056).
#[derive(Debug, Deserialize)]
struct WorkspacePathQuery {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    attempt: Option<String>,
}

/// Split a browse path into clean, non-empty segments — rejecting any `.`/`..`
/// so a listing/fetch can never escape the snapshot root.
fn workspace_segments(path: &str) -> Result<Vec<String>, ApiError> {
    let mut segs = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(ApiError::NotFound);
        }
        segs.push(part.to_string());
    }
    Ok(segs)
}

/// Walk `segments` down from `root`, returning the [`scarab_storage::TreeTarget`]
/// they name (a sub-tree or a blob) plus whether the final entry is a symlink
/// (a blob whose content is the link target path, ADR-0061 s7 — `false` for the
/// root itself), or `NotFound` if any segment is missing.
async fn workspace_walk(
    cas: &Arc<dyn scarab_storage::Cas>,
    root: scarab_storage::TreeHash,
    segments: &[String],
) -> Result<(scarab_storage::TreeTarget, bool), ApiError> {
    use scarab_storage::TreeTarget;
    let mut cursor = TreeTarget::Tree(root);
    let mut symlink = false;
    for seg in segments {
        let tree = match cursor {
            TreeTarget::Tree(h) => h,
            // A path component descends into a file — no such directory. A
            // symlink is a blob too, so a path THROUGH one is refused rather
            // than resolved (the snapshot walk never follows links).
            TreeTarget::Blob(_) => return Err(ApiError::NotFound),
        };
        let entries = cas
            .tree_entries(&tree)
            .await
            .map_err(|_| ApiError::NotFound)?;
        let entry = entries
            .into_iter()
            .find(|e| &e.name == seg)
            .ok_or(ApiError::NotFound)?;
        symlink = entry.is_symlink();
        cursor = entry.target;
    }
    Ok((cursor, symlink))
}

/// Read a step's output snapshot root hash, or `None` if it produced none.
/// With `attempt`, reads that attempt's immutable root (ADR-0056) instead of
/// the latest evidence.
async fn step_snapshot_root(
    st: &AppState,
    run: &RunId,
    step: &StepId,
    attempt: Option<&str>,
) -> Result<Option<scarab_storage::TreeHash>, ApiError> {
    let root = match attempt {
        Some(a) => {
            st.db
                .attempt_output(run, step, &AttemptId(a.to_string()))
                .await?
        }
        None => st.db.step_output(run, step).await?,
    };
    Ok(root.map(scarab_storage::TreeHash))
}

/// List a directory inside a step's output workspace snapshot. The
/// live Pod workspace is gone once the step ends (`restartPolicy: Never`); what
/// survives is the content-addressed snapshot, walked read-only here. Read at
/// the run's tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/workspace",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        ("path" = Option<String>, Query, description = "sub-path within the snapshot (default = root)"),
        ("attempt" = Option<String>, Query, description = "attempt id — that attempt's immutable snapshot instead of the latest")
    ),
    responses((status = 200, body = WorkspaceListing), (status = 404, description = "no such run/path or browse disabled"))
)]
async fn list_workspace(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
    Query(q): Query<WorkspacePathQuery>,
) -> Result<Json<WorkspaceListing>, ApiError> {
    use scarab_storage::TreeTarget;
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    let cas = st.workspace_cas.as_ref().ok_or(ApiError::NotFound)?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    let path = q.path.unwrap_or_default();
    let segments = workspace_segments(&path)?;
    let root = match step_snapshot_root(&st, &run, &StepId(step), q.attempt.as_deref()).await? {
        Some(r) => r,
        // No snapshot yet — a running step, a gate, or a non-snapshotting
        // backend. Report unavailable rather than 404 so the UI can explain.
        None => {
            return Ok(Json(WorkspaceListing {
                path,
                available: false,
                entries: Vec::new(),
            }))
        }
    };
    let tree = match workspace_walk(cas, root, &segments).await?.0 {
        TreeTarget::Tree(h) => h,
        // The path names a file, not a directory.
        TreeTarget::Blob(_) => return Err(ApiError::NotFound),
    };
    let mut entries: Vec<WorkspaceEntryDto> = Vec::new();
    for e in cas
        .tree_entries(&tree)
        .await
        .map_err(|_| ApiError::NotFound)?
    {
        // A symlink is a blob whose CONTENT is the link target path, marked by
        // the mode file-type bits (ADR-0061 s7, git-bug 1344d1d) — name it for
        // what the filesystem it represents held, never as a plain file. The
        // target blob is a path (tiny), so resolve it inline for the listing.
        let (kind, target) = match (&e.target, e.is_symlink()) {
            (TreeTarget::Tree(_), _) => ("dir", None),
            (TreeTarget::Blob(h), true) => {
                let target = cas
                    .get_blob(h)
                    .await
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b).into_owned());
                ("symlink", target)
            }
            (TreeTarget::Blob(_), false) => ("file", None),
        };
        entries.push(WorkspaceEntryDto {
            name: e.name,
            kind: kind.to_string(),
            target,
        });
    }
    // Directories first, then lexicographic — a conventional file listing
    // (symlinks group with files).
    entries.sort_by(|a, b| (a.kind != "dir", &a.name).cmp(&(b.kind != "dir", &b.name)));
    Ok(Json(WorkspaceListing {
        path,
        available: true,
        entries,
    }))
}

/// Stream one file's bytes from a step's output workspace snapshot.
/// Read at the run's tenant; immutable content.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/workspace/file",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        ("path" = String, Query, description = "file path within the snapshot"),
        ("attempt" = Option<String>, Query, description = "attempt id — that attempt's immutable snapshot instead of the latest")
    ),
    responses(
        (status = 200, description = "the file bytes. For a symlink the body is the link \
            TARGET PATH (that is all the snapshot stores for it), flagged by the \
            `X-Scarab-Symlink: 1` response header — it is never the target's content"),
        (status = 404, description = "no such file or browse disabled")
    )
)]
async fn get_workspace_file(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
    Query(q): Query<WorkspacePathQuery>,
) -> Result<Response, ApiError> {
    use scarab_storage::TreeTarget;
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    let cas = st.workspace_cas.as_ref().ok_or(ApiError::NotFound)?;
    let path = q.path.unwrap_or_default();
    let segments = workspace_segments(&path)?;
    if segments.is_empty() {
        return Err(ApiError::NotFound);
    }
    let root = step_snapshot_root(&st, &run, &StepId(step), q.attempt.as_deref())
        .await?
        .ok_or(ApiError::NotFound)?;
    let (blob, symlink) = match workspace_walk(cas, root, &segments).await? {
        (TreeTarget::Blob(h), symlink) => (h, symlink),
        (TreeTarget::Tree(_), _) => return Err(ApiError::NotFound),
    };
    let bytes = cas.get_blob(&blob).await.map_err(|_| ApiError::NotFound)?;
    // Serve text inline where it looks like UTF-8 (logs, source, configs); fall
    // back to octet-stream so a binary triggers a download rather than mojibake.
    let content_type = if std::str::from_utf8(&bytes).is_ok() {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    };
    let mut resp = bytes.into_response();
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static(content_type),
    );
    // A symlink's blob is the link TARGET PATH, not the target's content
    // (ADR-0061 s7). Streaming it is honest — that IS everything the snapshot
    // stores for the entry — but only with the flag that says so, so a client
    // never presents a path as if it were file contents (git-bug 1344d1d).
    if symlink {
        resp.headers_mut().insert(
            axum::http::HeaderName::from_static("x-scarab-symlink"),
            axum::http::HeaderValue::from_static("1"),
        );
    }
    Ok(resp)
}

/// WebSocket: an interactive debug shell into a **running** step's Pod (the
/// debug surface). Gated behind `Administer` — exec is the most privileged
/// surface. Only a running step has a live Pod (they are `restartPolicy: Never`
/// and gone once done), so a terminal/pending step is refused. Bridges the
/// Pod's TTY to the socket: client text/binary → shell stdin, shell output →
/// client. Disabled (404) unless an attacher is wired (k8s executor only).
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/attach",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded")
    ),
    responses(
        (status = 101, description = "WebSocket upgrade — interactive TTY into the running step's Pod"),
        (status = 400, description = "step is not running (no live Pod)"),
        (status = 404, description = "no such run/step, or attach disabled")
    )
)]
async fn attach_step(
    ws: WebSocketUpgrade,
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Administer, scope.as_ref()).await?;
    let attacher = st.attacher.as_ref().ok_or(ApiError::NotFound)?.clone();
    let step_id = StepId(step);
    let sr = st
        .db
        .steps_of_run(&run)
        .await?
        .into_iter()
        .find(|s| s.step == step_id)
        .ok_or(ApiError::NotFound)?;
    if sr.status != StepStatus::Running {
        return Err(ApiError::BadRequest(
            "step is not running — a debug shell needs a live Pod".into(),
        ));
    }
    let io = attacher
        .attach(&sr)
        .await
        .map_err(|e| ApiError::BadRequest(format!("attach failed: {e}")))?;
    Ok(ws
        .protocols([WS_PROTOCOL])
        .on_upgrade(move |socket| bridge_attach(socket, io)))
}

/// Pump bytes both ways between a WebSocket and an attached step shell until
/// either end closes. `_process` in the `AttachIo` keeps the Pod exec alive for
/// the lifetime of this task.
async fn bridge_attach(socket: WebSocket, io: scarab_executor_k8s::AttachIo) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut ws_tx, mut ws_rx) = socket.split();
    let scarab_executor_k8s::AttachIo {
        mut output,
        mut input,
        _process,
    } = io;
    let mut buf = [0u8; 8192];
    loop {
        tokio::select! {
            read = output.read(&mut buf) => match read {
                Ok(0) | Err(_) => break, // shell exited or stream error
                Ok(n) => {
                    if ws_tx.send(Message::Binary(Bytes::copy_from_slice(&buf[..n]))).await.is_err() {
                        break;
                    }
                }
            },
            msg = ws_rx.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    if input.write_all(t.as_bytes()).await.is_err() { break; }
                    let _ = input.flush().await;
                }
                Some(Ok(Message::Binary(b))) => {
                    if input.write_all(&b).await.is_err() { break; }
                    let _ = input.flush().await;
                }
                Some(Ok(Message::Close(_))) | None => break,
                _ => {} // ping/pong handled by axum
            },
        }
    }
    // Hold the exec process until the pump ends.
    drop(_process);
}

/// WebSocket: reproduce a **finished** step in a fresh ephemeral Pod — its
/// image, its output workspace snapshot re-materialized at `/workspace` —
/// running `sleep` so the operator can shell in and debug. The
/// live-attach surface needs a still-running step; this one works after the fact.
/// Gated behind `Administer`; the debug Pod is TTL-bounded and torn down when
/// the socket closes. Disabled (404) unless a debug launcher is wired (k8s only).
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/debug-pod",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded")
    ),
    responses(
        (status = 101, description = "WebSocket upgrade — interactive TTY into a fresh reproduction Pod"),
        (status = 404, description = "no such run/step, no step spec, or debug-pod disabled"),
        (status = 409, description = "the step was inlined from a library version yanked in the run's org")
    )
)]
async fn debug_pod_step(
    ws: WebSocketUpgrade,
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Administer, scope.as_ref()).await?;
    let launcher = st
        .debug_launcher
        .as_ref()
        .ok_or(ApiError::NotFound)?
        .clone();
    let step = StepId(step);
    let (sr, image, resources, snapshot) = debug_pod_plan(st.db.as_ref(), &run, &step).await?;
    // ADR-0076 §6: a debug Pod runs the Step's image, so a Step inlined from
    // a yanked library version gets none, as a launch would not.
    refuse_yanked_step(&st, &run, &step, "no debug Pod starts").await?;
    Ok(ws
        .protocols([WS_PROTOCOL])
        .on_upgrade(move |mut socket| async move {
            let _ = socket
                .send(Message::Text(
                    "provisioning debug pod (re-materializing workspace)…\r\n".into(),
                ))
                .await;
            match launcher
                .launch_debug(&sr, &image, &resources, snapshot.as_deref(), 3600)
                .await
            {
                Ok(dp) => {
                    match launcher.attach_debug(&dp.name).await {
                        Ok(io) => {
                            let _ = socket.send(Message::Text("\r\n".into())).await;
                            bridge_attach(socket, io).await;
                        }
                        Err(e) => {
                            let _ = socket
                                .send(Message::Text(format!("attach failed: {e}\r\n").into()))
                                .await;
                        }
                    }
                    // Throwaway: tear the reproduction Pod down when the shell ends.
                    let _ = launcher.teardown_debug(&dp.name).await;
                }
                Err(e) => {
                    let _ = socket
                        .send(Message::Text(format!("debug pod failed: {e}\r\n").into()))
                        .await;
                }
            }
        }))
}

/// What a debug Pod reproduces of a finished step: the step, the image it ran
/// and its output snapshot. The image is the stored spec's, rendered the way
/// its launch rendered it (ADR-0041, ADR-0076): a stored image may hold
/// `${{ … }}`, which is a template, not an image.
async fn debug_pod_plan(
    db: &dyn Db,
    run: &RunId,
    step: &StepId,
) -> Result<
    (
        scarab_engine::StepRun,
        String,
        scarab_pipeline::Resources,
        Option<String>,
    ),
    ApiError,
> {
    let sr = db
        .steps_of_run(run)
        .await?
        .into_iter()
        .find(|s| &s.step == step)
        .ok_or(ApiError::NotFound)?;
    let spec = db
        .step_spec(run, step)
        .await?
        .ok_or_else(|| ApiError::BadRequest("no step spec — cannot reproduce this step".into()))?;
    let spec = scarab_engine::render::render_launch_spec(db, run, step, spec)
        .await?
        .map_err(|reason| {
            ApiError::BadRequest(format!("the step's image does not render: {reason}"))
        })?;
    let snapshot = db.step_output(run, step).await?;
    Ok((sr, spec.image, spec.resources, snapshot))
}

/// In-repo directory holding pipeline definitions (ADR-0010). Every
/// `*.yaml`/`*.yml` directly under it is a pipeline, discovered and evaluated on
/// a trigger.
pub const CONFIG_DIR: &str = ".scarab";

/// Is `path` a pipeline definition file under [`CONFIG_DIR`] (a `.yaml`/`.yml`)?
fn is_pipeline_file(path: &str) -> bool {
    path.ends_with(".yaml") || path.ends_with(".yml")
}

/// Error building a triggered run from a forge event.
#[derive(Debug, thiserror::Error)]
pub enum TriggerError {
    #[error(transparent)]
    Forge(scarab_forge::ForgeError),
    #[error("pipeline: {0}")]
    Pipeline(String),
    #[error("config is not valid UTF-8")]
    NotUtf8,
    /// A target Environment's `require_reason` guardrail (ADR-0057 §3) blocked a
    /// reasonless human dispatch at the admission gate — fail-closed, no run
    /// created. Carries the joined violation(s), surfaced like a missing approval.
    #[error("{0}")]
    ReasonRequired(String),
    #[error(transparent)]
    Db(#[from] DbError),
}

/// The `(repo, ref, pipeline)` auto-cancel key for an event, or `None` for
/// events that shouldn't auto-cancel (cron/manual/api/…). Keyed by pipeline
/// (`pipeline` = its `.scarab/*.yaml` path) so a newer run of one pipeline
/// supersedes only older runs of the *same* pipeline on the same ref, not its
/// siblings (ADR-0011, 0032).
fn supersede_key(event: &scarab_forge::Event, pipeline: &str) -> Option<String> {
    use scarab_forge::Event;
    let repo = event.repo()?;
    let scope = match event {
        Event::Push { r#ref, .. } => r#ref.clone(),
        Event::PullRequest { number, .. } => format!("pr-{number}"),
        // A follow-up is keyed by its upstream's ref, so a newer chain on the
        // same branch or pull request cancels an older one, as a push does.
        Event::Upstream { r#ref, .. } if !r#ref.is_empty() => r#ref.clone(),
        _ => return None,
    };
    Some(format!("{}/{}:{scope}:{pipeline}", repo.owner, repo.name))
}

/// The ref/SHA to read the pipeline config at — the event's commit where
/// available (immutable, ADR-0032), else a branch/tag ref.
fn config_ref(event: &scarab_forge::Event) -> String {
    use scarab_forge::Event;
    match event {
        Event::Push { after, .. } => after.clone(),
        Event::PullRequest { head, .. } => head.clone(),
        Event::Tag { tag, .. } | Event::Release { tag, .. } => format!("refs/tags/{tag}"),
        // A manual/api dispatch carries the resolved commit it runs against as
        // `sha` (ADR-0043): the config is read — and the Run pinned — at that
        // commit, exactly like Push reads at `after`. The symbolic `ref` is used
        // only for allowed_refs matching (see `Event::protection_ref`).
        Event::Manual { sha, .. } | Event::Api { sha, .. } | Event::Cron { sha, .. } => sha.clone(),
        // A follow-up builds the commit its upstream Run built.
        Event::Upstream { sha, .. } => sha.clone(),
        _ => "HEAD".to_string(),
    }
}

/// The resolved commit an event pinned to, for the run's `origin_sha` — only
/// the events that carry a concrete commit. A `Tag`/`Release` normalizes to a
/// tag name (no SHA in the payload) and repo-less events have none, so both are
/// `None`; the symbolic ref still lands in `origin_ref` via [`Event::protection_ref`].
fn origin_sha(event: &scarab_forge::Event) -> Option<String> {
    use scarab_forge::Event;
    match event {
        Event::Push { after, .. } => Some(after.clone()),
        Event::PullRequest { head, .. } => Some(head.clone()),
        Event::Manual { sha, .. }
        | Event::Api { sha, .. }
        | Event::Cron { sha, .. }
        | Event::Upstream { sha, .. } => Some(sha.clone()),
        _ => None,
    }
}

/// The pull-request number for a `pull_request` event, for `origin_pr_number`.
fn origin_pr_number(event: &scarab_forge::Event) -> Option<i64> {
    match event {
        scarab_forge::Event::PullRequest { number, .. } => Some(*number as i64),
        _ => None,
    }
}

/// The PR **base** branch for a `pull_request` event, for `origin_pr_base`
/// (ADR-0057, the `base ← head` display). `None` for every other kind, and when
/// the payload carried no base ref.
fn origin_pr_base(event: &scarab_forge::Event) -> Option<String> {
    match event {
        scarab_forge::Event::PullRequest { base, .. } if !base.is_empty() => Some(base.clone()),
        _ => None,
    }
}

/// The PR **head** branch for a `pull_request` event, for `origin_pr_head`
/// (the runs list's `head → base`). `None` for every other kind, and when the
/// payload carried no head ref.
fn origin_pr_head(event: &scarab_forge::Event) -> Option<String> {
    match event {
        scarab_forge::Event::PullRequest { head_branch, .. } if !head_branch.is_empty() => {
            Some(head_branch.clone())
        }
        _ => None,
    }
}

/// "Commit a file, done" (ADR-0010): on a normalized `event`, discover every
/// pipeline under `.scarab/` at the triggering ref, compile each, and durably
/// create a Run for each whose `on:` matches this event. Returns the new run ids
/// (empty when there is no config, or no pipeline's trigger matches).
///
/// Pipelines are evaluated independently and in a deterministic (path-sorted)
/// order. Every file is compiled before any Run is created: a file that
/// fails to compile fails the whole trigger and nothing runs (a broken
/// pipeline is a submit-time error, ADR-0009), and the check of every
/// pipeline the event would have started fails on the commit. A pipeline
/// whose `when:` cannot be decided, or that admission
/// **refuses** (a disallowed ref, an unknown Environment, an ineligible
/// Project — ADR-0037, ADR-0071), is skipped on its own and never aborts the
/// delivery: the other pipelines still run.
///
/// `ports` are the stores admission reads ([`AdmissionPorts`]).
///
/// The run ids only; [`trigger_runs_from_event`] also reports the
/// pipelines the Environment or a Policy refused.
pub async fn trigger_run_from_event(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
) -> Result<Vec<RunId>, TriggerError> {
    Ok(trigger_runs_from_event(forge, db, clock, ports, event)
        .await?
        .runs)
}

/// The stores Run admission reads, beside the run store itself. Each `None`
/// is a hand-built state (a test, or the inline dev stack); `main.rs` wires
/// both.
#[derive(Clone, Copy, Default)]
pub struct AdmissionPorts<'a> {
    /// Org-level Environment governance (ADR-0071). `None`: a deploy is
    /// admitted as an undefined environment was before ADR-0071
    /// ([`GovernedRules::Unwired`]).
    pub governance: Option<&'a dyn scarab_project::EnvironmentGovernanceStore>,
    /// Stored Policies (ADR-0075), consulted at `run.create`. `None`: no
    /// Policy is consulted and no decision recorded.
    pub policies: Option<&'a dyn scarab_policy::store::PolicyStore>,
    /// The org's installed libraries (ADR-0076): compiling resolves `lib:`
    /// against them, and admission refuses a yanked version. `None`: no
    /// `lib:` target resolves, and nothing is checked for yanks.
    pub libraries: Option<&'a dyn scarab_policy::library::LibraryStore>,
    /// The org's plugin installations (ADR-0076 §7): compiling resolves
    /// `plugin:<installation>/<gate>` against the gates of those that may
    /// resolve gates. `None`: no `plugin:` target resolves.
    pub plugins: Option<&'a dyn scarab_plugin::PluginStore>,
    /// What links a webhook actor to a Principal (ADR-0069) for the
    /// `run.create` input. Unset: a webhook Run has no `principal`.
    pub links: ActorLinks<'a>,
    /// The forge connection registry, which `event.repo.clone_url` is
    /// computed from at Run creation (ADR-0076 §9). Unset: a repo is read
    /// from public github.com.
    pub connections: Option<&'a dyn scarab_forge::ForgeConnectionStore>,
    /// The keys a step author's `k8s_overlay` may set (the placement
    /// config's `author_overlay`). `None`: the shipped default.
    pub author_overlay: Option<&'a scarab_executor_k8s::AuthorOverlayConfig>,
    /// The placement config the k8s executor applies; Run admission checks
    /// each Step's `placement_profiles` against its registry. `None`: not
    /// checked (another executor).
    pub placement: Option<&'a scarab_executor_k8s::PlacementConfig>,
    /// Each org's Fork Run approval setting (ADR-0086 §9). `None`: every
    /// org has the default, `agent_started`.
    pub fork_run_approval: Option<&'a dyn scarab_identity::ForkRunApprovalStore>,
}

/// The stores that resolve a webhook actor to a Principal (ADR-0069): the
/// forge connection serving the repo, the login provider whose accounts are
/// that forge's, and the identity pinned by the actor's immutable id.
#[derive(Clone, Copy, Default)]
pub struct ActorLinks<'a> {
    pub connections: Option<&'a dyn scarab_forge::ForgeConnectionStore>,
    pub identities: Option<&'a dyn scarab_identity::IdentityStore>,
    pub providers: &'a [Arc<oauth::OAuthAuthenticator>],
}

impl ActorLinks<'_> {
    /// The Principal linked to `event`'s actor, as its id and handle. For a
    /// dispatch, the actor IS a Principal's handle (ADR-0075 §2, ADR-0080
    /// §4): it is looked up for its id (no identity store: the handle is the
    /// id). For a webhook: `None` for an actor with no immutable id, and
    /// when the repo has no forge connection, the forge no login provider,
    /// or the account no Principal. A store failure is an error, so a Policy
    /// that names Principals is never evaluated as if the actor had none.
    async fn principal_of(
        &self,
        event: &scarab_forge::Event,
        repo: &scarab_forge::RepoRef,
    ) -> Result<Option<policy_checkpoints::Named>, TriggerError> {
        let store_err = |what: &str, e: String| {
            TriggerError::Db(DbError::Other(format!(
                "{what}: {e}; the Run was not created because its actor could not be resolved"
            )))
        };
        if let scarab_forge::Event::Manual { actor, .. } | scarab_forge::Event::Api { actor, .. } =
            event
        {
            if actor.is_empty() {
                return Ok(None);
            }
            let found = match self.identities {
                Some(identities) => scarab_identity::lookup_principal(identities, actor)
                    .await
                    .map_err(|e| store_err("identities", e.to_string()))?,
                None => None,
            };
            return Ok(Some(match found {
                Some(p) => policy_checkpoints::Named {
                    id: p.id,
                    handle: p.handle,
                },
                None => policy_checkpoints::Named {
                    id: actor.clone(),
                    handle: actor.clone(),
                },
            }));
        }
        let (Some(actor_id), Some(connections), Some(identities)) =
            (event.actor_id(), self.connections, self.identities)
        else {
            return Ok(None);
        };
        let Some(resolved) = connections
            .resolve(repo)
            .await
            .map_err(|e| store_err("forge connections", e.to_string()))?
        else {
            return Ok(None);
        };
        let base_url = resolved.connection.base_url.trim_end_matches('/');
        let Some(provider) = self
            .providers
            .iter()
            .find(|p| p.forge_url() == Some(base_url))
        else {
            return Ok(None);
        };
        let Some(pinned) = identities
            .pinned(provider.provider_id(), actor_id)
            .await
            .map_err(|e| store_err("identities", e.to_string()))?
        else {
            return Ok(None);
        };
        Ok(
            scarab_identity::resolve_principal_record(identities, &pinned)
                .await
                .map_err(|e| store_err("identities", e.to_string()))?
                .map(|p| policy_checkpoints::Named {
                    id: p.id,
                    handle: p.handle,
                }),
        )
    }
}

impl<'a> AdmissionPorts<'a> {
    /// Environment governance only; no Policies.
    pub fn governance(
        governance: Option<&'a dyn scarab_project::EnvironmentGovernanceStore>,
    ) -> Self {
        AdmissionPorts {
            governance,
            policies: None,
            libraries: None,
            plugins: None,
            links: ActorLinks::default(),
            connections: None,
            author_overlay: None,
            placement: None,
            fork_run_approval: None,
        }
    }

    /// The same ports, resolving `lib:` against `libraries` (ADR-0076).
    pub fn with_libraries(
        mut self,
        libraries: &'a dyn scarab_policy::library::LibraryStore,
    ) -> Self {
        self.libraries = Some(libraries);
        self
    }

    /// The same ports, consulting `policies` at `run.create`.
    pub fn with_policies(mut self, policies: &'a dyn scarab_policy::store::PolicyStore) -> Self {
        self.policies = Some(policies);
        self
    }
}

/// A pipeline a delivery did not run because its Environment does not exist
/// in the Org or does not admit this Project (ADR-0071 §2, §10), or because a
/// `run.create` Policy denied it (ADR-0075). Reported in the webhook delivery
/// body: for a pipeline whose name the ADR-0071 migration could never see (it
/// had never run), this is the only place the refusal surfaces besides the
/// server log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefusedPipeline {
    /// The pipeline file, e.g. `.scarab/deploy.yaml`.
    pub pipeline: String,
    /// The Environment it named; absent for a Policy refusal of a Pipeline
    /// that names none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// What is missing and who can fix it, or what the Policies denied.
    pub reason: String,
    /// The recorded PolicyDecision, in the org's decision log, for a Policy
    /// refusal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    /// Each Policy deny message, naming its Policy, for a Policy refusal.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<String>,
}

/// What one delivery did: the Runs it created and the pipelines refused (by
/// an Environment, a Policy, or a `when:` that could not be decided). A
/// `RefNotAllowed` skip is not listed — a
/// branch-scoped Environment ignoring other branches is the rule working.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TriggerOutcome {
    pub runs: Vec<RunId>,
    pub refused: Vec<RefusedPipeline>,
    /// What earlier tries of the same webhook delivery decided (ADR-0083 §3).
    pub earlier: Vec<EarlierOutcome>,
    /// The Pipeline files left undecided for a redelivery: not read, or
    /// their decision not recorded.
    pub undecided: Vec<String>,
    /// The Pipeline files this try decided without a Run or a listed
    /// refusal: no match, every Step excluded, a ref not allowed, not run.
    pub not_run: Vec<String>,
    /// A Pipeline whose Run another try is still creating (ADR-0083 §4).
    pub busy: bool,
    /// On the webhook path, the compile error that stopped the delivery
    /// (ADR-0009): found by this try or recorded by an earlier one.
    pub compile_error: Option<String>,
}

/// A Pipeline an earlier try of the same webhook delivery decided, as the
/// answer lists it under `earlier` (ADR-0083 §3): its Run, its refusal's
/// reason kind, or why it was not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EarlierOutcome {
    pub pipeline: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_run: Option<String>,
}

/// [`trigger_run_from_event`], also reporting every pipeline refused as
/// `UnknownEnvironment` / `NotEligible` or by a Policy.
pub async fn trigger_runs_from_event(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
) -> Result<TriggerOutcome, TriggerError> {
    // A cron fire starts one named Pipeline through the scheduler's own
    // path (`schedules::fire`), never every Pipeline that declares `cron`.
    if matches!(event, scarab_forge::Event::Cron { .. }) {
        return Ok(TriggerOutcome::default());
    }
    let read = read_event_pipelines(forge, event, &config_ref(event)).await?;
    trigger_runs_from_files(
        forge,
        db,
        clock,
        ports,
        event,
        &read.files,
        read.complete,
        None,
    )
    .await
}

/// The `.scarab/` Pipeline files of an event, read at its commit.
struct EventPipelines {
    /// Each file and its YAML. Libraries are kept: the caller skips them.
    files: Vec<(String, String)>,
    /// Every read either succeeded or the forge said the file is not there.
    /// `false` when a read failed some other way (a timeout, a `5xx`): the
    /// files are still used to trigger, as before, but the cron schedule
    /// index is not rewritten from an incomplete list (git-bug 5d5fc8a).
    complete: bool,
    /// `.scarab/` was listed: `false` when the listing itself failed.
    listed: bool,
    /// The files whose read failed.
    unread: Vec<String>,
}

/// The pauses before the second and third try of a forge read of the
/// Pipeline files that failed with [`Api`](scarab_forge::ForgeError::Api)
/// (a timeout, a `5xx`).
const PIPELINE_READ_RETRY_PAUSES: [std::time::Duration; 2] = [
    std::time::Duration::from_millis(500),
    std::time::Duration::from_secs(2),
];

/// `read` tried up to three times while it fails with
/// [`Api`](scarab_forge::ForgeError::Api), pausing
/// [`PIPELINE_READ_RETRY_PAUSES`] between tries. Any other answer is final.
async fn forge_read_retried<T, F, Fut>(mut read: F) -> Result<T, scarab_forge::ForgeError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, scarab_forge::ForgeError>>,
{
    for pause in PIPELINE_READ_RETRY_PAUSES {
        match read().await {
            Err(scarab_forge::ForgeError::Api(e)) => {
                tracing::debug!(error = %e, "forge read of the Pipeline files failed; retrying");
                tokio::time::sleep(pause).await;
            }
            answer => return answer,
        }
    }
    read().await
}

/// The event's `.scarab/` Pipeline files and their YAML, read at `git_ref`
/// (the event's commit, [`config_ref`], or the commit its delivery is pinned
/// to). An absent directory yields nothing (not an error); a file that
/// vanished between list and read is left out. A read that fails with
/// [`Api`](scarab_forge::ForgeError::Api) is tried three times
/// ([`forge_read_retried`]) before the list is marked incomplete.
async fn read_event_pipelines(
    forge: &dyn scarab_forge::ForgePort,
    event: &scarab_forge::Event,
    git_ref: &str,
) -> Result<EventPipelines, TriggerError> {
    let mut read = EventPipelines {
        files: Vec::new(),
        complete: true,
        listed: true,
        unread: Vec::new(),
    };
    let Some(repo) = event.repo() else {
        return Ok(read);
    };
    let entries =
        match forge_read_retried(|| forge.list_dir_at_ref(repo, git_ref, CONFIG_DIR)).await {
            Ok(e) => e,
            Err(scarab_forge::ForgeError::Api(_)) => {
                read.complete = false;
                read.listed = false;
                return Ok(read);
            }
            Err(e) => return Err(TriggerError::Forge(e)),
        };
    let mut paths: Vec<String> = entries
        .into_iter()
        .filter(|p| is_pipeline_file(p))
        .collect();
    paths.sort();
    for path in paths {
        let file = path.as_str();
        let bytes = match forge_read_retried(|| forge.read_file_at_ref(repo, git_ref, file)).await {
            Ok(b) => b,
            // A listed file that vanished between list and read → skip it.
            Err(scarab_forge::ForgeError::NotFound(_)) => continue,
            // A failed read skips the file too, as it always did, but the
            // list is no longer the whole of `.scarab/`.
            Err(scarab_forge::ForgeError::Api(_)) => {
                read.complete = false;
                read.unread.push(path.clone());
                continue;
            }
            Err(e) => return Err(TriggerError::Forge(e)),
        };
        let yaml = String::from_utf8(bytes).map_err(|_| TriggerError::NotUtf8)?;
        read.files.push((path, yaml));
    }
    Ok(read)
}

/// A try of a webhook delivery as Run creation sees it (ADR-0083): the key
/// its outcomes are recorded under, the commit it reads `.scarab/` at, and
/// the head a later try checks.
pub(crate) struct DeliveryRun {
    connection_id: String,
    delivery_id: String,
    forge: scarab_forge::ForgeKind,
    /// This try inserted the delivery row (§5: it behaves as today).
    first: bool,
    /// When the delivery arrived.
    at: Timestamp,
    /// The head a later try checks; `None` when the rule does not apply.
    head: Option<DeliveryHead>,
    /// The commit `.scarab/` and its libraries are read at.
    read_ref: String,
    /// `read_ref` when it is a commit the first try pinned; `None` when this
    /// try reads at a symbolic ref.
    read_sha: Option<String>,
    /// The Pipeline files this try could not read.
    unread: Vec<String>,
}

/// The ref or pull request a delivery is about, and its commit when the
/// delivery arrived (ADR-0083 §5).
pub(crate) struct DeliveryHead {
    scope: scarab_engine::HeadScope,
    sha: String,
    /// What a `not_head` status names: "`refs/heads/main`", "pull request #7".
    name: String,
}

impl DeliveryRun {
    fn key(&self, pipeline: &str) -> scarab_engine::DeliveryPipeline {
        scarab_engine::DeliveryPipeline {
            connection_id: self.connection_id.clone(),
            delivery_id: self.delivery_id.clone(),
            pipeline: pipeline.to_string(),
            forge: self.forge.as_str().to_string(),
        }
    }
}

/// What a recorded outcome means to a later try (ADR-0083 §4).
enum Revisit {
    /// Decided: skipped.
    Decided,
    /// Its Run is still being created, maybe by another try now.
    Busy,
    /// Its Run's creation never finished: this try replaces it.
    Replace(RunId),
}

/// [`Revisit`] for `recorded`. A Run older than the unfinished-creation
/// bound, or already ended, is ended `Failed` here (a compare-and-set from
/// `Pending`) before it is replaced.
async fn revisit(
    db: &dyn Db,
    recorded: &scarab_engine::DeliveryOutcome,
    now: Timestamp,
) -> Result<Revisit, DbError> {
    let (scarab_engine::DeliveryOutcomeKind::Run, Some(run)) =
        (recorded.outcome, recorded.run_id.as_ref())
    else {
        return Ok(Revisit::Decided);
    };
    let Some(state) = db.run_creation_state(run).await? else {
        return Ok(Revisit::Decided);
    };
    if !state.creating || state.replaced_by.is_some() {
        return Ok(Revisit::Decided);
    }
    if state.status == RunStatus::Pending {
        if now.0 - state.created_at.0 < scarab_engine::UNFINISHED_CREATION_BOUND_MS {
            return Ok(Revisit::Busy);
        }
        if let Err(e) = scarab_engine::fail_run_creation(
            db,
            run,
            scarab_engine::scheduler::UNFINISHED_CREATION_REASON.to_string(),
            now,
        )
        .await
        {
            // A conflict is the sweep, another try, or the stalled try
            // finishing it first: read it again.
            tracing::debug!(run = %run.0, error = %e, "ending an unfinished Run before its replacement");
            let again = db.run_creation_state(run).await?;
            match again {
                None => return Ok(Revisit::Decided),
                Some(s) if !s.creating || s.replaced_by.is_some() => return Ok(Revisit::Decided),
                // Not ended: the store would refuse the replacement, and the
                // Run would stay unfinished under a finished delivery. Left
                // for a later try, as one still being written is.
                Some(s) if s.status == RunStatus::Pending => return Ok(Revisit::Busy),
                Some(_) => {}
            }
        }
    }
    // The store checks again, under a row lock, that the Run has ended and
    // is not finished or replaced (ADR-0083 §4).
    Ok(Revisit::Replace(run.clone()))
}

/// What an outcome write of one Pipeline did.
enum Recorded {
    Written,
    /// Another try decided this Pipeline first.
    Claimed(Option<scarab_engine::DeliveryOutcome>),
    /// The write failed: the Pipeline is left undecided.
    Failed,
}

impl From<Result<scarab_engine::OutcomeWrite, DbError>> for Recorded {
    fn from(w: Result<scarab_engine::OutcomeWrite, DbError>) -> Self {
        match w {
            Ok(scarab_engine::OutcomeWrite::Written) => Recorded::Written,
            Ok(scarab_engine::OutcomeWrite::Claimed(o)) => Recorded::Claimed(o),
            Err(e) => {
                tracing::warn!(error = %e, "recording a webhook delivery outcome failed");
                Recorded::Failed
            }
        }
    }
}

impl TriggerOutcome {
    /// Note an outcome an earlier try recorded (ADR-0083 §3).
    fn note_earlier(&mut self, recorded: &scarab_engine::DeliveryOutcome) {
        use scarab_engine::DeliveryOutcomeKind as K;
        let entry = match recorded.outcome {
            K::Run => EarlierOutcome {
                pipeline: recorded.pipeline.clone(),
                run_id: recorded.run_id.as_ref().map(|r| r.0.clone()),
                refused: None,
                not_run: None,
            },
            K::Refused => EarlierOutcome {
                pipeline: recorded.pipeline.clone(),
                run_id: None,
                refused: Some(recorded.reason_kind.clone().unwrap_or_default()),
                not_run: None,
            },
            K::NotRun => EarlierOutcome {
                pipeline: recorded.pipeline.clone(),
                run_id: None,
                refused: None,
                not_run: Some(recorded.reason_kind.clone().unwrap_or_default()),
            },
            K::NoMatch | K::AllExcluded | K::RefNotAllowed => EarlierOutcome {
                pipeline: recorded.pipeline.clone(),
                run_id: None,
                refused: None,
                not_run: None,
            },
        };
        self.earlier.push(entry);
    }

    /// Settle one Pipeline after its outcome write: `refused` is listed when
    /// this try recorded it.
    fn settle(&mut self, path: &str, recorded: Recorded, refused: Option<RefusedPipeline>) {
        match recorded {
            Recorded::Written => match refused {
                Some(refused) => self.refused.push(refused),
                None => self.not_run.push(path.to_string()),
            },
            Recorded::Claimed(Some(o)) => self.note_earlier(&o),
            Recorded::Claimed(None) => self.earlier.push(EarlierOutcome {
                pipeline: path.to_string(),
                run_id: None,
                refused: None,
                not_run: None,
            }),
            Recorded::Failed => self.undecided.push(path.to_string()),
        }
    }
}

/// Record that this try decided `path` without a Run and without a refusal
/// (`no_match`, `all_excluded`, `ref_not_allowed`), on the webhook path. A
/// Pipeline whose recorded Run is being replaced is overwritten as `not_run`
/// with the kind as its reason instead: the first try matched it.
async fn record_quiet_outcome(
    db: &dyn Db,
    delivery: Option<&DeliveryRun>,
    path: &str,
    kind: scarab_engine::DeliveryOutcomeKind,
    replaces: Option<&RunId>,
    now: Timestamp,
) -> Recorded {
    let Some(d) = delivery else {
        return Recorded::Written;
    };
    match replaces {
        None => db
            .record_delivery_outcome(&d.key(path), kind, now)
            .await
            .into(),
        Some(old) => db
            .record_delivery_refusal(
                &d.key(path),
                &scarab_engine::DeliveryRefusal {
                    outcome: scarab_engine::DeliveryOutcomeKind::NotRun,
                    reason_kind: kind.as_str().to_string(),
                    refused: None,
                    status: None,
                    replaces: Some(old.clone()),
                    at: now,
                },
            )
            .await
            .into(),
    }
}

/// One Pipeline `event` did not run: its refused-Run row (`record`: reason
/// kind, message, errors) and its `failure` status (`status`: the
/// Pipeline's name, the text, the UI page).
struct PipelineRefusal<'a> {
    path: &'a str,
    outcome: scarab_engine::DeliveryOutcomeKind,
    reason_kind: &'a str,
    record: Option<(String, Vec<CompileErrorDto>)>,
    status: Option<(String, String, String)>,
    replaces: Option<RunId>,
}

/// Record a refusal. Off the webhook path, as before: the status is queued
/// and the refused row written, each best effort. On it (ADR-0083 §2): the
/// outcome, the refused row and the status in one transaction, once per
/// delivery and Pipeline.
async fn record_pipeline_refusal(
    db: &dyn Db,
    clock: &dyn Clock,
    event: &scarab_forge::Event,
    delivery: Option<&DeliveryRun>,
    r: PipelineRefusal<'_>,
) -> Recorded {
    let Some(d) = delivery else {
        if let Some((name, description, target)) = &r.status {
            enqueue_refusal_status(db, clock, event, r.path, name, description, target).await;
        }
        if let Some((message, errors)) = r.record {
            record_refusal(db, clock, event, r.path, r.reason_kind, message, &errors).await;
        }
        return Recorded::Written;
    };
    let now = clock.now().await;
    let refused = r.record.and_then(|(message, errors)| {
        refused_run_row(event, r.path, r.reason_kind, message, &errors, now)
    });
    let status = r.status.as_ref().and_then(|(name, description, target)| {
        refusal_status_message(event, r.path, name, description, target, now)
    });
    db.record_delivery_refusal(
        &d.key(r.path),
        &scarab_engine::DeliveryRefusal {
            outcome: r.outcome,
            reason_kind: r.reason_kind.to_string(),
            refused,
            status,
            replaces: r.replaces,
            at: now,
        },
    )
    .await
    .into()
}

/// A pull request event that says it is the repository's own code, checked
/// with the forge before it is trusted (git-bug 14a694f): `head_branch` must
/// be a branch of the repository whose commit is the pull request's `head`.
/// `None` when the event stands as it is (not a pull request, already fork
/// code, or confirmed); otherwise the event marked fork code. No such branch,
/// a branch at another commit and a forge error all read as fork code, so
/// the Run is still created, with the fork limits.
///
/// The adapters decide `fork` from the payload alone, where an AGit-flow
/// pull request (pushed to `refs/for/<branch>` with read access) looks like
/// one from a branch of the repository. A branch that moved between the
/// delivery and this check also reads as fork code, and its Run gets the
/// fork limits; the next push to the pull request is checked again. One
/// forge call per same-repository pull request event.
async fn confirm_pull_request_origin(
    forge: &dyn scarab_forge::ForgePort,
    event: &scarab_forge::Event,
) -> Option<scarab_forge::Event> {
    let scarab_forge::Event::PullRequest {
        repo,
        number,
        head,
        head_branch,
        fork: false,
        ..
    } = event
    else {
        return None;
    };
    let branch = head_branch
        .strip_prefix("refs/heads/")
        .unwrap_or(head_branch);
    let why = if !scarab_forge::pull_request_head_is_branch(branch) {
        format!("its head `{head_branch}` is not a branch name")
    } else {
        match forge
            .ref_commit(repo, scarab_forge::RefKind::Branch, branch)
            .await
        {
            Ok(Some(sha)) if sha == *head => return None,
            Ok(Some(sha)) => format!("branch `{branch}` is at {sha}, not at its head {head}"),
            Ok(None) => format!("the repository has no branch `{branch}`"),
            Err(e) => format!("the forge could not say where branch `{branch}` is: {e}"),
        }
    };
    tracing::warn!(
        org = %repo.owner,
        project = %repo.name,
        pull_request = number,
        reason = %why,
        "a pull request from the repository is run as fork code"
    );
    let mut confirmed = event.clone();
    if let scarab_forge::Event::PullRequest { fork, .. } = &mut confirmed {
        *fork = true;
    }
    Some(confirmed)
}

/// [`trigger_runs_from_event`] over Pipeline files already read at the
/// event's commit ([`read_event_pipelines`]). `complete` says `files` is the
/// whole of `.scarab/` at that commit: each Run started then records which
/// of them follow it (`on: upstream:`), so its `run_finished` needs no forge
/// read when nothing does.
///
/// With `delivery` (the webhook path, ADR-0083), what each file decided is
/// recorded once per delivery: the outcomes earlier tries recorded are read
/// first and those files are not decided again; a file that could not be
/// read, or whose decision could not be recorded (a store or admission
/// error), is left undecided for a redelivery and the others go on; a file
/// that does not compile is reported in the outcome rather than as an error.
///
/// Without it, a [`TriggerError::Forge`] comes only from reading an
/// `invoke:` library, before any Run or refusal is recorded.
#[allow(clippy::too_many_arguments)] // the delivery's context beside the trigger's
pub(crate) async fn trigger_runs_from_files(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
    files: &[(String, String)],
    complete: bool,
    delivery: Option<&DeliveryRun>,
) -> Result<TriggerOutcome, TriggerError> {
    // A pull request the payload calls the repository's own code is
    // confirmed with the forge first; every trigger path comes through here.
    let confirmed = confirm_pull_request_origin(forge, event).await;
    let event = confirmed.as_ref().unwrap_or(event);
    let Some(repo) = event.repo() else {
        return Ok(TriggerOutcome::default());
    };
    let git_ref = delivery.map_or_else(|| config_ref(event), |d| d.read_ref.clone());
    // The commit the files were read at, recorded with each Run's Pipeline
    // file: without a delivery, `git_ref` is the event's commit where it has
    // one ([`config_ref`]).
    let read_sha = match delivery {
        Some(d) => d.read_sha.clone(),
        None => origin_sha(event),
    }
    .filter(|sha| !sha.is_empty());
    // `event.changed_paths` (git-bug 418f55e): a push's (ADR-0081) and a
    // pull request's are asked of the forge once, and only when a Pipeline
    // reads them; a push payload may already have decided them (a new
    // branch, a forced push, ...).
    let mut ctx = event.when_context();
    let mut paths = event.changed_paths();
    let kind = event.trigger_kind();
    let mut outcome = TriggerOutcome::default();
    // The org's installed libraries, read once for the whole delivery.
    let installed = installed_libraries(ports.libraries, ports.plugins, &repo.owner)
        .await
        .map_err(TriggerError::Db)?;
    // ADR-0083 §3: what earlier tries of this delivery decided, read once.
    let recorded: std::collections::BTreeMap<String, scarab_engine::DeliveryOutcome> =
        match delivery {
            Some(d) => db
                .delivery_outcomes(&d.connection_id, &d.delivery_id)
                .await?
                .into_iter()
                .map(|o| (o.pipeline.clone(), o))
                .collect(),
            None => Default::default(),
        };
    let recorded_broken = recorded
        .values()
        .find(|o| {
            o.outcome == scarab_engine::DeliveryOutcomeKind::Refused
                && o.reason_kind.as_deref() == Some(scarab_engine::REASON_COMPILE)
        })
        .map(|o| o.pipeline.clone());
    let now = clock.now().await;
    // Every Pipeline file is compiled before any Run is created. A file that
    // does not compile fails the whole delivery and nothing runs (ADR-0009).
    // Each carries the unfinished Run it replaces, if any (ADR-0083 §4).
    let mut compiled: Vec<(&String, &str, scarab_pipeline::PipelineIr, Option<RunId>)> = Vec::new();
    let mut broken: Vec<(&String, &str, String, Option<RunId>)> = Vec::new();
    for (path, yaml) in files {
        let yaml = yaml.as_str();
        // A library (`kind: library`, ADR-0076 §2) runs only where it is
        // invoked, wherever it sits under `.scarab/`.
        if scarab_pipeline::is_library(yaml) {
            continue;
        }
        // A follow-up already started by an earlier delivery of the same
        // `run_finished` (its id is derived, [`run_id_for`]).
        if matches!(event, scarab_forge::Event::Upstream { .. })
            && db.run_status(&run_id_for(event, path)).await?.is_some()
        {
            continue;
        }
        let mut replaces = None;
        if let Some(o) = recorded.get(path) {
            match revisit(db, o, now).await {
                Ok(Revisit::Decided) => {
                    outcome.note_earlier(o);
                    continue;
                }
                Ok(Revisit::Busy) => {
                    outcome.busy = true;
                    continue;
                }
                Ok(Revisit::Replace(old)) => replaces = Some(old),
                Err(e) => {
                    tracing::warn!(pipeline = %path, error = %e, "reading a recorded Run failed");
                    outcome.undecided.push(path.clone());
                    continue;
                }
            }
        }
        // Pre-fetch transitive `invoke:` libraries at this ref and compile
        // (ADR-0038) — the shared read-at-ref → compile primitive also used by
        // the manual/api dispatch path.
        match prefetch_libs_and_compile(forge, repo, &git_ref, yaml, &installed).await {
            Ok(ir) => compiled.push((path, yaml, ir, replaces)),
            Err(TriggerError::Pipeline(text)) => broken.push((path, yaml, text, replaces)),
            // A library the forge could not read: undecided, read again by
            // the next try (ADR-0083 §1).
            Err(e) if delivery.is_some() => {
                tracing::warn!(pipeline = %path, error = %e, "a Pipeline's library could not be read");
                outcome.undecided.push(path.clone());
            }
            // Before anything is recorded for the delivery. This is the only
            // `TriggerError::Forge` this function returns.
            Err(e) => return Err(e),
        }
    }
    // A file this try could not read and no try decided.
    if let Some(d) = delivery {
        outcome.undecided.extend(
            d.unread
                .iter()
                .filter(|path| !recorded.contains_key(*path))
                .cloned(),
        );
    }

    let trigger = DeliveryTrigger {
        forge,
        event,
        kind: kind.as_str(),
    };
    // ADR-0083 §3: a file found broken by this try, or recorded broken by
    // an earlier one, stops every Pipeline not yet decided.
    let first_broken = broken
        .first()
        .map(|(path, _, text, _)| ((*path).clone(), text.clone()))
        .or_else(|| {
            recorded_broken.map(|path| {
                let text = format!("{path} does not compile");
                (path, text)
            })
        });
    if let Some((first_broken, first_text)) = first_broken {
        refuse_uncompiled_delivery(
            db,
            clock,
            &trigger,
            &compiled,
            &broken,
            &first_broken,
            (&mut ctx, &mut paths),
            delivery,
            &mut outcome,
        )
        .await;
        tracing::warn!(
            org = %repo.owner,
            project = %repo.name,
            pipeline = %first_broken,
            "no pipeline run: a pipeline file does not compile"
        );
        if delivery.is_none() {
            return Err(TriggerError::Pipeline(first_text));
        }
        outcome.compile_error = Some(first_text);
        return Ok(outcome);
    }

    // The head rule's answer, once asked (ADR-0083 §5).
    let mut head_moved: Option<Result<bool, String>> = None;
    for (path, yaml, ir, replaces) in compiled {
        let name = run_pipeline_name(&ir, path);
        // A Pipeline whose Run a first try began matched then; its trigger
        // is not decided again (ADR-0083 §1).
        if replaces.is_none() {
            // A `when:` that cannot be decided refuses this Pipeline only: it
            // is recorded and its check fails, and the files after it are
            // still evaluated (git-bug 2a680c8).
            match trigger.decide(&ir, &mut ctx, &mut paths).await {
                TriggerDecision::Matches => {}
                TriggerDecision::NoMatch => {
                    let recorded = record_quiet_outcome(
                        db,
                        delivery,
                        path,
                        scarab_engine::DeliveryOutcomeKind::NoMatch,
                        None,
                        now,
                    )
                    .await;
                    outcome.settle(path, recorded, None);
                    continue;
                }
                TriggerDecision::Undecided(message) => {
                    refuse_undecided_when(
                        db,
                        clock,
                        event,
                        path,
                        &ir,
                        message,
                        delivery,
                        None,
                        &mut outcome,
                    )
                    .await;
                    continue;
                }
            }
        }
        // A chain of follow-ups stops at a pipeline already in it (a loop)
        // and at its length cap; either is a refused Run.
        if let scarab_forge::Event::Upstream { chain, .. } = event {
            let refusal = if chain.contains(&name) {
                Some(format!(
                    "pipeline `{name}` is already in this chain of upstream Runs ({}), so it \
                     would start itself again",
                    chain.join(" → ")
                ))
            } else if chain.len() >= scarab_pipeline::MAX_UPSTREAM_CHAIN {
                Some(format!(
                    "this chain of upstream Runs ({}) is {} pipelines long, the most one chain \
                     may be",
                    chain.join(" → "),
                    chain.len()
                ))
            } else {
                None
            };
            if let Some(message) = refusal {
                enqueue_refusal_status(
                    db,
                    clock,
                    event,
                    path,
                    &name,
                    &message,
                    &repo_page_path(&repo.owner, &repo.name),
                )
                .await;
                let errors = vec![CompileErrorDto::other(message.clone())];
                record_refusal(db, clock, event, path, "upstream", message, &errors).await;
                continue;
            }
        }

        // Step-level `when:` guards against the event context (ADR-0009, 0033):
        // guarded-off steps are kept in the DAG but marked Skipped, so the engine
        // transitively skips their descendants. A pipeline whose every step is
        // excluded starts no run. A guard that cannot be decided refuses this
        // Pipeline only, as a trigger's `when:` does.
        let excluded = match scarab_pipeline::excluded_steps(&ir, &ctx) {
            Ok(excluded) => excluded,
            Err(e) => {
                let message = format!("a Step's `when:` could not be decided: {e}");
                refuse_undecided_when(
                    db,
                    clock,
                    event,
                    path,
                    &ir,
                    message,
                    delivery,
                    replaces,
                    &mut outcome,
                )
                .await;
                continue;
            }
        };
        if excluded.len() == ir.steps.len() {
            let recorded = record_quiet_outcome(
                db,
                delivery,
                path,
                scarab_engine::DeliveryOutcomeKind::AllExcluded,
                replaces.as_ref(),
                now,
            )
            .await;
            outcome.settle(path, recorded, None);
            continue;
        }

        // ADR-0083 §5: a later try creates nothing for a push, a pull
        // request or a comment on a pull request whose head has moved: a
        // delivery of the same ref or pull request arrived later at another
        // commit. Asked once per try, when the first Pipeline would run.
        if let Some((d, head)) = delivery.and_then(|d| d.head.as_ref().map(|h| (d, h))) {
            if !d.first {
                if head_moved.is_none() {
                    let query = scarab_engine::HeadQuery {
                        org: repo.owner.clone(),
                        project: repo.name.clone(),
                        scope: head.scope.clone(),
                        head_sha: head.sha.clone(),
                        after: d.at,
                    };
                    head_moved = Some(db.head_moved(&query).await.map_err(|e| e.to_string()));
                }
                match head_moved.clone().unwrap_or(Ok(false)) {
                    Ok(false) => {}
                    Ok(true) => {
                        let reason = format!("not run: no longer the head of {}", head.name);
                        tracing::warn!(
                            org = %repo.owner,
                            project = %repo.name,
                            pipeline = %path,
                            "pipeline {reason}"
                        );
                        let recorded = record_pipeline_refusal(
                            db,
                            clock,
                            event,
                            delivery,
                            PipelineRefusal {
                                path,
                                outcome: scarab_engine::DeliveryOutcomeKind::NotRun,
                                reason_kind: scarab_engine::REASON_NOT_HEAD,
                                record: None,
                                status: Some((
                                    name.clone(),
                                    reason.clone(),
                                    repo_page_path(&repo.owner, &repo.name),
                                )),
                                replaces,
                            },
                        )
                        .await;
                        outcome.settle(
                            path,
                            recorded,
                            Some(RefusedPipeline {
                                pipeline: path.clone(),
                                environment: ir.environment.clone(),
                                reason,
                                decision_id: None,
                                messages: Vec::new(),
                            }),
                        );
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(pipeline = %path, error = %e, "the head rule could not be checked");
                        outcome.undecided.push(path.clone());
                        continue;
                    }
                }
            }
        }

        // Resolve governance, refuse what may not deploy, admit privilege
        // grants, and durably create the run — the shared admission primitive
        // the dispatch path also rides (ADR-0037/0039, ADR-0071). A refusal
        // skips this pipeline only (the dispatch path turns the same refusal
        // into a fail-closed error). Webhook-triggered runs supply no launch
        // parameters.
        let claim = delivery.map(|d| scarab_engine::DeliveryRunClaim {
            key: d.key(path),
            replaces: replaces.clone(),
            at: now,
        });
        let admission = match admit_and_create_run(
            forge,
            db,
            clock,
            ports,
            event,
            &ir,
            path,
            PipelineRead {
                yaml,
                sha: read_sha.as_deref(),
            },
            &excluded,
            None,
            claim.as_ref(),
        )
        .await
        {
            Ok(admission) => admission,
            // ADR-0083: a store or admission error leaves this Pipeline
            // undecided, for a redelivery; the others go on.
            Err(e) if delivery.is_some() => {
                tracing::warn!(
                    org = %repo.owner,
                    project = %repo.name,
                    pipeline = %path,
                    error = %e,
                    "pipeline left undecided: its Run could not be created"
                );
                outcome.undecided.push(path.clone());
                continue;
            }
            Err(e) => return Err(e),
        };
        let admission_run = match &admission {
            Admission::Ended(run) => Some(run.clone()),
            _ => None,
        };
        match admission {
            Admission::Created(run) => {
                record_path_filter_note(db, clock, &run, &ir, kind.as_str(), &ctx, &paths).await;
                if complete {
                    let at = clock.now().await;
                    record_followups(db, &run, &name, files, at).await;
                }
                outcome.runs.push(run)
            }
            // Another try decided it first (ADR-0083 §2), or this try's Run
            // was ended or replaced while it was written (§4).
            Admission::Claimed | Admission::Ended(_) => {
                let recorded = match delivery {
                    Some(d) => db
                        .delivery_outcomes(&d.connection_id, &d.delivery_id)
                        .await
                        .ok()
                        .and_then(|all| all.into_iter().find(|o| &o.pipeline == path)),
                    None => None,
                };
                // The outcome still names this try's own Run, which the
                // sweep ended: nothing is decided until a redelivery
                // replaces it.
                let own = match (&admission_run, &recorded) {
                    (Some(run), Some(o)) => o.run_id.as_ref() == Some(run),
                    _ => false,
                };
                if own {
                    outcome.undecided.push(path.clone());
                } else {
                    outcome.settle(path, Recorded::Claimed(recorded), None);
                }
            }
            Admission::Refused(refusal) => {
                let entry = refused_pipeline_entry(&refusal, &ir, path, event, repo);
                let recorded = match admission_refusal_record(&refusal, &repo.owner, &repo.name) {
                    // A branch-scoped Environment ignoring every other branch
                    // is the rule working, not news: silent, as it always was.
                    None => {
                        record_quiet_outcome(
                            db,
                            delivery,
                            path,
                            scarab_engine::DeliveryOutcomeKind::RefNotAllowed,
                            replaces.as_ref(),
                            now,
                        )
                        .await
                    }
                    // A refused Pipeline posts its check as `failure`, saying
                    // why, so a required check does not wait for a Run that
                    // will not come.
                    Some((reason_kind, message, errors)) => {
                        let status = admission_refusal_status(&refusal, &repo.owner, &repo.name)
                            .map(|(description, target)| (name.clone(), description, target));
                        record_pipeline_refusal(
                            db,
                            clock,
                            event,
                            delivery,
                            PipelineRefusal {
                                path,
                                outcome: scarab_engine::DeliveryOutcomeKind::Refused,
                                reason_kind,
                                // Off the webhook path admission recorded it.
                                record: delivery.map(|_| (message, errors)),
                                status,
                                replaces,
                            },
                        )
                        .await
                    }
                };
                outcome.settle(path, recorded, entry);
            }
        }
    }
    Ok(outcome)
}

/// The body entry, and the log line, of a Pipeline admission refused
/// (ADR-0071 §2, ADR-0075 §9, ADR-0076): `None` for a ref the Environment
/// does not allow, which is silent.
fn refused_pipeline_entry(
    refusal: &AdmissionRefusal,
    ir: &scarab_pipeline::PipelineIr,
    path: &str,
    event: &scarab_forge::Event,
    repo: &scarab_forge::RepoRef,
) -> Option<RefusedPipeline> {
    let reason = admission_refusal_message(refusal, &repo.owner, &repo.name);
    let (environment, decision_id, messages) = match refusal {
        AdmissionRefusal::RefNotAllowed => return None,
        // ADR-0071 §2, §10: an Environment that does not exist or does not
        // admit this Project is a configuration gap an operator must see.
        // Logged AND returned: the delivery body is where a forge's "recent
        // deliveries" view shows it.
        AdmissionRefusal::UnknownEnvironment { environment }
        | AdmissionRefusal::NotEligible { environment } => {
            tracing::warn!(
                org = %repo.owner,
                project = %repo.name,
                pipeline = %path,
                trigger = event.trigger_kind().as_str(),
                "deploy pipeline not run: {reason}"
            );
            (Some(environment.clone()), None, Vec::new())
        }
        // ADR-0075 §9: a `run.create` Policy denied this Run. Its decision
        // is in the org's decision log; the body names it and carries every
        // message.
        AdmissionRefusal::PolicyDenied {
            decision_id,
            messages,
        } => {
            tracing::warn!(
                org = %repo.owner,
                project = %repo.name,
                pipeline = %path,
                trigger = event.trigger_kind().as_str(),
                decision = %decision_id,
                "pipeline not run: {reason}"
            );
            (
                ir.environment.clone(),
                Some(decision_id.clone()),
                messages.clone(),
            )
        }
        AdmissionRefusal::LibraryYanked { messages }
        | AdmissionRefusal::EventField { messages }
        | AdmissionRefusal::ForgeToken { messages }
        | AdmissionRefusal::Sandbox { messages }
        | AdmissionRefusal::MissingApprovalGate { messages } => {
            tracing::warn!(
                org = %repo.owner,
                project = %repo.name,
                pipeline = %path,
                "pipeline not run: {reason}"
            );
            (ir.environment.clone(), None, messages.clone())
        }
    };
    Some(RefusedPipeline {
        pipeline: path.to_string(),
        environment,
        reason,
        decision_id,
        messages,
    })
}

/// Pre-fetch a pipeline's transitive `invoke:` library sources at `read_ref`
/// (ADR-0038) and compile the authored `yaml` against them. Compilation is pure;
/// the I/O — fetching the referenced `.scarab/**` sources at the ref — happens
/// here. `invoke_refs` returns only path-safe keys; the fetch is **transitive**
/// (a library referenced by a library is fetched too) via a `seen`-guarded
/// worklist so an invoke cycle terminates (the cycle itself is reported by
/// compile). A library that vanished between list and read surfaces as a compile
/// diagnostic ("no library found at …"), not a fetch error.
///
/// `lib:` targets resolve against `installed`, the org's installed libraries
/// ([`installed_libraries`]); nothing is fetched for them (ADR-0076 §1).
///
/// Shared by [`trigger_run_from_event`] (looping over discovered pipelines) and
/// [`dispatch_run`] (one named pipeline) so both produce byte-identical IR.
async fn prefetch_libs_and_compile(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    read_ref: &str,
    yaml: &str,
    installed: &scarab_pipeline::Libraries,
) -> Result<scarab_pipeline::PipelineIr, TriggerError> {
    let mut libs = std::collections::BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut worklist: Vec<String> = scarab_pipeline::invoke_refs(yaml);
    while let Some(lib_path) = worklist.pop() {
        if !seen.insert(lib_path.clone()) {
            continue;
        }
        let file = lib_path.as_str();
        match forge_read_retried(|| forge.read_file_at_ref(repo, read_ref, file)).await {
            Ok(bytes) => {
                let src = String::from_utf8(bytes).map_err(|_| TriggerError::NotUtf8)?;
                worklist.extend(scarab_pipeline::invoke_refs(&src));
                libs.insert(lib_path, src);
            }
            // Not there: compile reports "no library found at ...".
            Err(scarab_forge::ForgeError::NotFound(_)) => continue,
            // A forge that failed three times says nothing about the file:
            // compiling without it would refuse the Pipeline for an outage.
            Err(e) => return Err(TriggerError::Forge(e)),
        }
    }
    let libraries = scarab_pipeline::Libraries {
        files: libs,
        ..installed.clone()
    };
    let (ir, warnings) = compile_bounded(yaml.to_string(), libraries)
        .await
        .map_err(TriggerError::Pipeline)?;
    // Non-fatal lint diagnostics (ADR-0045), surfaced on the compile path —
    // warnings only, never failures.
    for warning in warnings {
        tracing::warn!(lint = %warning, "pipeline lint");
    }
    Ok(ir)
}

/// What `lib:` and `plugin:` resolve to in `org` (ADR-0076 §4, §7): its
/// installed libraries, and the gates of its plugin installations that may
/// resolve gates. `files` is left empty for the caller. A store failure is an
/// error, so a Pipeline is never compiled as if something were not
/// installed.
pub(crate) async fn installed_libraries(
    libraries: Option<&dyn scarab_policy::library::LibraryStore>,
    plugins: Option<&dyn scarab_plugin::PluginStore>,
    org: &str,
) -> Result<scarab_pipeline::Libraries, DbError> {
    let installed = match libraries {
        Some(l) => l
            .installed_for_compile(org)
            .await
            .map_err(|e| DbError::Other(format!("library store: {e}")))?,
        None => Default::default(),
    };
    let plugin_gates = match plugins {
        Some(p) => plugin::admin::gates_for_compile(p, org).await?,
        None => Default::default(),
    };
    Ok(scarab_pipeline::Libraries {
        files: Default::default(),
        installed,
        plugin_gates,
    })
}

/// The longest the server waits for one Pipeline compile.
pub(crate) const COMPILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Compile `yaml` against `libraries` (the `file:` sources read at the
/// caller's ref and the org's installed libraries) and lint it, on a
/// blocking thread so a compile never holds an async worker, waiting at
/// most [`COMPILE_TIMEOUT`]. Every compile the server runs goes through
/// here. The compiler bounds its own work (source and IR size, matrix and
/// invoke limits), so a compile that times out still ends; its thread is
/// left to finish and its result dropped. A compile error, a timeout and a
/// panic in the compiler are each an `Err` with the reason.
pub(crate) async fn compile_bounded(
    yaml: String,
    libraries: scarab_pipeline::Libraries,
) -> Result<(scarab_pipeline::PipelineIr, Vec<String>), String> {
    let compiled = off_runtime(COMPILE_TIMEOUT, move || {
        scarab_pipeline::compile_with_libraries(&yaml, &libraries).map(|ir| {
            let warnings = scarab_pipeline::lint(&ir);
            (ir, warnings)
        })
    })
    .await
    .map_err(|why| format!("the pipeline compiler {why}"))?;
    compiled.map_err(|e| e.to_string())
}

/// Run `f` on a blocking thread, waiting at most `timeout`. `Err` says why
/// there is no result: `f` panicked, or did not finish in time (its thread
/// is left to finish).
async fn off_runtime<T: Send + 'static>(
    timeout: std::time::Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    match tokio::time::timeout(timeout, tokio::task::spawn_blocking(f)).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(format!("stopped: {e}")),
        Err(_) => Err(format!(
            "did not finish within {} seconds",
            timeout.as_secs_f64()
        )),
    }
}

/// Why admission refused to create a Deploy Run. Every refusal is decided
/// **before** the Run is persisted, so a refused Run never launches a Pod or
/// resolves a secret (ADR-0071 §2: eligibility is checked at Run creation).
#[derive(Debug, Clone, PartialEq, Eq)]
enum AdmissionRefusal {
    /// The event's symbolic ref is not allowed by the effective allowed refs
    /// (ADR-0037), or it has none and some layer restricts refs.
    RefNotAllowed,
    /// The pipeline names an Environment its Org does not have. Before
    /// ADR-0071 such a name deployed with no rules at all; §10 ends that
    /// coexistence — the migration created an Environment for every name it
    /// could see, so this is a name no Run had used before.
    UnknownEnvironment { environment: String },
    /// The Environment exists but its EnvironmentProjectEligibility does not
    /// admit this Project (ADR-0071 §2).
    NotEligible { environment: String },
    /// A `run.create` Policy denied the Run (ADR-0075). `decision_id` is the
    /// recorded PolicyDecision; `messages` name the Policy each came from.
    PolicyDenied {
        decision_id: String,
        messages: Vec<String>,
    },
    /// The Run uses a library version yanked in its org (ADR-0076 §6), a
    /// PolicyInvariant: checked whether or not any Policy exists, and no
    /// Policy can allow it. Each message names the version and the reason.
    LibraryYanked { messages: Vec<String> },
    /// The Pipeline reads an `event` field the trigger does not have, or
    /// one whose value fails its check (ADR-0076 §9).
    EventField { messages: Vec<String> },
    /// A Step asks for a forge credential it may not have (ADR-0076 §9), a
    /// PolicyInvariant like a yank.
    ForgeToken { messages: Vec<String> },
    /// A Step asks for a sandbox its library is not trusted for (ADR-0018,
    /// amendment of 2026-11-12), a PolicyInvariant like a yank.
    Sandbox { messages: Vec<String> },
    /// Steps use the Environment's authority with no `manual` gate upstream,
    /// and the Environment, which has approvers, refuses such a Run instead
    /// of adding a gate (missing-gate mode `refuse`, ADR-0078 §3).
    MissingApprovalGate { messages: Vec<String> },
}

/// What admission fixed for a Run besides its governance (ADR-0076 §9),
/// which [`persist_run_from_ir`] stores.
struct AdmittedFacts<'a> {
    /// The checked `event` values every launch renders.
    event: &'a serde_json::Map<String, serde_json::Value>,
    /// Steps that hold a long-lived forge credential only because their
    /// library is trusted, each with that library's content hash: they
    /// consume no workspace.
    trusted_only: &'a std::collections::BTreeMap<String, String>,
    /// Steps admitted to their sandbox, each with the content hash of the
    /// library version the org trusts for it.
    sandbox: &'a std::collections::BTreeMap<String, String>,
    /// `registry_auth` Steps that may receive the registry credential, and
    /// those that may receive the forge-derived one, each with the content
    /// hash of the library version the org trusts for it.
    registry: &'a forge_token::RegistryAdmission,
    /// The Run's cache scope ([`run_cache_scope`]); `None` turns its Cache
    /// off.
    cache_scope: Option<scarab_engine::CacheScope>,
    /// The keys a step author's `k8s_overlay` may set
    /// ([`AdmissionPorts::author_overlay`]).
    author_overlay: &'a scarab_executor_k8s::AuthorOverlayConfig,
    /// The placement config whose profile registry each Step's
    /// `placement_profiles` are checked against ([`AdmissionPorts::placement`]).
    placement: Option<&'a scarab_executor_k8s::PlacementConfig>,
}

/// The cache scope a new Run gets (git-bug efcec77, 31a2533): its symbolic
/// ref with the default branch's scope as the fallback read, and
/// `env:<name>` beside it when an Environment governs it and it is not a
/// pull request. A Step uses `env:<name>` only once an approved Environment
/// approval gate admits it. A pull request (the event is one, or the Run is
/// locked out as a fork) that names an Environment gets no Environment
/// scope, so it never writes what that Environment's Runs restore. The
/// forge is asked for the default branch only when that fallback can
/// matter: a Run with a ref whose Pipeline declares a `cache:`. Asking is
/// best-effort: a forge that cannot answer leaves the Run with no fallback
/// (its first build on a new ref is cold), never a failed creation.
async fn run_cache_scope(
    forge: &dyn scarab_forge::ForgePort,
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
    gov: &RunGovernance,
) -> Option<scarab_engine::CacheScope> {
    let (environment, locked_out) = match gov {
        RunGovernance::Governed {
            environment,
            locked_out,
            ..
        } => (Some(environment.as_str()), *locked_out),
        RunGovernance::Ungoverned => (None, false),
    };
    let pull_request = locked_out || event.trigger_kind() == scarab_forge::TriggerKind::PullRequest;
    let git_ref = event.protection_ref();
    let environment =
        scarab_engine::CacheScope::environment_scope(environment, git_ref.as_deref(), pull_request);
    let mut default_branch = None;
    if git_ref.is_some() && ir.steps.iter().any(|s| s.cache.is_some()) {
        if let Some(repo) = event.repo() {
            match forge.default_branch(repo).await {
                Ok(branch) => default_branch = Some(branch),
                Err(e) => tracing::warn!(
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    error = %e,
                    "could not read the default branch: this Run's Cache has no fallback"
                ),
            }
        }
    }
    scarab_engine::CacheScope::for_run(
        environment,
        git_ref.as_deref(),
        default_branch.as_deref(),
        pull_request,
    )
}

/// The outcome of admitting one compiled pipeline (ADR-0037, ADR-0071 §2):
/// the Run created, or why not. A missing `require_reason` reason is an
/// error rather than a refusal — an answerable request, surfaced like a
/// missing approval (ADR-0057 §3).
#[derive(Debug)]
enum Admission {
    Created(RunId),
    Refused(AdmissionRefusal),
    /// The webhook path only (ADR-0083 §2): another try of the delivery
    /// recorded this Pipeline first, and nothing of this try's Run exists.
    Claimed,
    /// The webhook path only (ADR-0083 §4): this try wrote the Run's first
    /// row, and the Run was ended (the creation sweep) or replaced before
    /// its creation finished.
    Ended(RunId),
}

/// Governance resolved once for a run from its `environment:` reference
/// (ADR-0037/0039, ADR-0071), so `ir.environment` is unpacked a single time and
/// every downstream admission/persistence site reads intent instead of
/// re-deriving it.
///
/// The variant is the **deploy vs ordinary-CI** discriminator: targeting an
/// Environment makes a run a deploy (opts out of newest-wins auto-cancel,
/// ADR-0032, and records a deploy context). What governs the deploy is the
/// nested [`GovernedRules`].
// Built once per admitted pipeline and dropped with it, never held in bulk,
// so the size gap between the variants costs nothing worth a Box.
#[allow(clippy::large_enum_variant)]
enum RunGovernance {
    /// No `environment:` referenced: an ordinary CI run. Permissive on refs,
    /// fail-closed on governed grants, eligible for auto-cancel.
    Ungoverned,
    /// The pipeline targets an Environment — a deploy — that admitted this
    /// Project.
    Governed {
        environment: String,
        /// A fork PR locked out of this environment's secrets is also locked out
        /// of its governed privilege grants (ADR-0039).
        locked_out: bool,
        rules: GovernedRules,
    },
}

/// What a Deploy Run is governed by.
enum GovernedRules {
    /// No governance store is wired. Only a hand-built `AppState` (a test,
    /// or the inline dev stack) can be in this state — `main.rs` always wires
    /// the Postgres store. It decides exactly as an environment that was
    /// referenced but undefined did before ADR-0071: any ref, no reason
    /// check, no governed grants and no raw overlay.
    Unwired,
    /// The Environment's baseline merged with this Project's overlay
    /// (ADR-0071 §3), and the Project's own privilege grant there (§8 —
    /// never merged with anything).
    Resolved {
        protection: scarab_project::EffectiveProtection,
        privilege_grant: Option<scarab_project::EnvironmentProjectPrivilegeGrant>,
    },
}

/// The privilege grant a step's request is decided against (ADR-0039,
/// ADR-0071 §8): `None` when the run targets no Environment that can grant
/// anything (ordinary CI, an inline API run, the unwired legacy path) —
/// governed grants then "require a target Environment" — and `Some(grant)`
/// when it does, `grant` being the Project's grant there, if it holds one.
type PrivilegeGrantScope<'a> = Option<Option<&'a scarab_project::EnvironmentProjectPrivilegeGrant>>;

impl RunGovernance {
    /// The effective protection rules, when an Environment resolved them.
    /// `None` for an ordinary run and for the unwired legacy path — both
    /// permissive on refs.
    fn protection(&self) -> Option<&scarab_project::EffectiveProtection> {
        match self {
            RunGovernance::Governed {
                rules: GovernedRules::Resolved { protection, .. },
                ..
            } => Some(protection),
            _ => None,
        }
    }

    /// Where this run's step privileges are decided ([`PrivilegeGrantScope`]).
    fn privilege_grant_scope(&self) -> PrivilegeGrantScope<'_> {
        match self {
            RunGovernance::Governed {
                rules:
                    GovernedRules::Resolved {
                        privilege_grant, ..
                    },
                ..
            } => Some(privilege_grant.as_ref()),
            _ => None,
        }
    }

    /// Whether a fork PR is locked out of the target environment's secrets and,
    /// by extension, its governed privilege grants (ADR-0039).
    fn locked_out(&self) -> bool {
        matches!(
            self,
            RunGovernance::Governed {
                locked_out: true,
                ..
            }
        )
    }
}

/// A governance store failure: the store is down or holds a row this binary
/// cannot read. A 500, never a silent "no rules" — that would be fail-open.
fn governance_store_err(e: scarab_project::OrgEnvironmentError) -> TriggerError {
    TriggerError::Db(DbError::Other(format!("environment governance store: {e}")))
}

/// Resolve a run's [`RunGovernance`] from the pipeline's `environment:`
/// reference — or the reason it may not deploy at all — reading the
/// Environment, the Project's eligibility, overlay and privilege grant in one
/// consistent read ([`EnvironmentGovernanceStore::deploy_governance`]).
///
/// **Fail-closed** (ADR-0071 §2, §10): a name the Org has no Environment for
/// is [`AdmissionRefusal::UnknownEnvironment`], and an Environment that does
/// not admit this Project is [`AdmissionRefusal::NotEligible`] — both before
/// anything is persisted. Only an unwired store ([`GovernedRules::Unwired`])
/// keeps the pre-ADR-0071 permissive reading.
///
/// [`EnvironmentGovernanceStore::deploy_governance`]: scarab_project::EnvironmentGovernanceStore::deploy_governance
async fn resolve_governance(
    store: Option<&dyn scarab_project::EnvironmentGovernanceStore>,
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
    repo: &scarab_forge::RepoRef,
) -> Result<Result<RunGovernance, AdmissionRefusal>, TriggerError> {
    let Some(env_name) = &ir.environment else {
        return Ok(Ok(RunGovernance::Ungoverned));
    };
    let rules = match store {
        None => GovernedRules::Unwired,
        Some(store) => {
            let Some(governance) = store
                .deploy_governance(&repo.owner, &repo.name, env_name)
                .await
                .map_err(governance_store_err)?
            else {
                return Ok(Err(AdmissionRefusal::UnknownEnvironment {
                    environment: env_name.clone(),
                }));
            };
            if !governance.eligible {
                return Ok(Err(AdmissionRefusal::NotEligible {
                    environment: env_name.clone(),
                }));
            }
            GovernedRules::Resolved {
                protection: governance.effective_protection(),
                privilege_grant: governance.privilege_grant,
            }
        }
    };
    Ok(Ok(RunGovernance::Governed {
        environment: env_name.clone(),
        locked_out: fork_policy(event, env_name).secrets_locked_out,
        rules,
    }))
}

/// Resolve the target Environment's governance, refuse an unknown
/// Environment, an ineligible Project or a disallowed ref, enforce
/// `require_reason`, admit per-step privilege grants, and durably create the
/// run for a single compiled pipeline — the admission primitive shared by the
/// webhook trigger path and [`dispatch_run`]. A refusal is
/// [`Admission::Refused`] (the caller decides whether it is a warned skip or
/// a hard error); nothing is persisted for it.
///
/// A dispatch is a *trigger, never authority* (ADR-0043 §6): it rides the exact
/// same Environment protection (approvers, wait timer, allowed-refs, concurrency)
/// as a webhook deploy — there is no gate-bypass here. `params`, when supplied,
/// are the already-resolved launch parameters frozen onto the run (ADR-0043 §5).
#[allow(clippy::too_many_arguments)] // a cohesive admission routine; splitting hides the flow
/// [`admit_unrecorded`], recording a refusal (other than a ref an
/// Environment does not allow, which is the rule working) so the Runs list
/// can show it (ADR-0076).
#[allow(clippy::too_many_arguments)]
async fn admit_and_create_run(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
    path: &str,
    read: PipelineRead<'_>,
    excluded: &[String],
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    claim: Option<&scarab_engine::DeliveryRunClaim>,
) -> Result<Admission, TriggerError> {
    let admission = admit_unrecorded(
        forge, db, clock, ports, event, ir, path, read, excluded, params, claim,
    )
    .await?;
    // On the webhook path the caller records the refusal with its delivery
    // outcome, in one transaction (ADR-0083 §2).
    if claim.is_some() {
        return Ok(admission);
    }
    if let (Admission::Refused(refusal), Some(repo)) = (&admission, event.repo()) {
        if let Some((kind, message, errors)) =
            admission_refusal_record(refusal, &repo.owner, &repo.name)
        {
            record_refusal(db, clock, event, path, kind, message, &errors).await;
        }
    }
    Ok(admission)
}

/// The refused-Run row of an admission refusal: its reason kind, message
/// and errors. `None` for a ref an Environment does not allow, which is the
/// rule working and is not recorded.
fn admission_refusal_record(
    refusal: &AdmissionRefusal,
    org: &str,
    project: &str,
) -> Option<(&'static str, String, Vec<CompileErrorDto>)> {
    let (kind, messages): (&str, &[String]) = match refusal {
        AdmissionRefusal::RefNotAllowed => return None,
        AdmissionRefusal::UnknownEnvironment { .. } | AdmissionRefusal::NotEligible { .. } => {
            ("environment", &[])
        }
        AdmissionRefusal::PolicyDenied { messages, .. } => ("policy", messages),
        AdmissionRefusal::LibraryYanked { messages } => ("yanked", messages),
        AdmissionRefusal::EventField { messages } => ("event_field", messages),
        AdmissionRefusal::ForgeToken { messages } => ("forge_token", messages),
        AdmissionRefusal::Sandbox { messages } => ("sandbox", messages),
        AdmissionRefusal::MissingApprovalGate { messages } => ("approval_gate", messages),
    };
    let message = admission_refusal_message(refusal, org, project);
    let errors: Vec<CompileErrorDto> = if messages.is_empty() {
        vec![CompileErrorDto::other(message.clone())]
    } else {
        messages
            .iter()
            .cloned()
            .map(CompileErrorDto::other)
            .collect()
    };
    Some((kind, message, errors))
}

/// Record that `event` did not become a Run of `pipeline` (ADR-0076). Best
/// effort: a failed write is logged and changes nothing about the refusal.
async fn record_refusal(
    db: &dyn Db,
    clock: &dyn Clock,
    event: &scarab_forge::Event,
    pipeline: &str,
    reason_kind: &str,
    message: String,
    errors: &[CompileErrorDto],
) {
    let now = clock.now().await;
    let Some(refused) = refused_run_row(event, pipeline, reason_kind, message, errors, now) else {
        return;
    };
    if let Err(e) = db.record_refused_run(&refused).await {
        tracing::warn!(
            org = %refused.org,
            project = %refused.project,
            pipeline = %refused.pipeline,
            error = %e,
            "recording a refused Run failed"
        );
    }
}

/// The refused-Run row recording that `event` did not become a Run of
/// `pipeline` (ADR-0076), or `None` for an event with no repository.
fn refused_run_row(
    event: &scarab_forge::Event,
    pipeline: &str,
    reason_kind: &str,
    message: String,
    errors: &[CompileErrorDto],
    now: Timestamp,
) -> Option<scarab_engine::RefusedRun> {
    let repo = event.repo()?;
    Some(scarab_engine::RefusedRun {
        id: 0,
        org: repo.owner.clone(),
        project: repo.name.clone(),
        pipeline: pipeline.to_string(),
        trigger_kind: event.trigger_kind().as_str().to_string(),
        actor: event.actor().map(str::to_string),
        git_ref: event.protection_ref(),
        sha: origin_sha(event),
        title: event.trigger_title(),
        reason_kind: reason_kind.to_string(),
        message,
        errors: serde_json::to_value(errors).unwrap_or(serde_json::Value::Array(Vec::new())),
        created_at: now,
    })
}

/// Record a Pipeline that did not compile for `event`, and pass the error on.
async fn record_compile_failure<T>(
    db: &dyn Db,
    clock: &dyn Clock,
    event: &scarab_forge::Event,
    pipeline: &str,
    compiled: Result<T, TriggerError>,
) -> Result<T, TriggerError> {
    if let Err(TriggerError::Pipeline(text)) = &compiled {
        let message = format!("pipeline: {text}");
        let errors = compile_errors(&message);
        record_refusal(db, clock, event, pipeline, "compile", message, &errors).await;
    }
    compiled
}

/// Outbox kind of the commit status for a pipeline refused on a forge
/// event: it did not compile, its `when:` could not be decided, a chain of
/// follow-ups refused it, or admission refused it. [`drain_forge_statuses`]
/// posts it beside the Runs' statuses, with the same retries and
/// dead-lettering.
pub const REFUSAL_STATUS: &str = "refusal_status";

/// The `failure` status text and link for an admission refusal: what an
/// org admin must do and the org's Environment settings for an Environment
/// refusal, the refusal's message and the repository page (where the
/// refused Run is listed) for every other one.
///
/// `RefNotAllowed` posts nothing: it is a branch-scoped Environment
/// ignoring other branches, and a red status on every feature branch push
/// would say nothing new.
fn admission_refusal_status(
    refusal: &AdmissionRefusal,
    org: &str,
    project: &str,
) -> Option<(String, String)> {
    match refusal {
        AdmissionRefusal::RefNotAllowed => None,
        AdmissionRefusal::UnknownEnvironment { environment } => Some((
            format!(
                "environment `{environment}` does not exist in org `{org}`: an org admin must \
                 create it and make `{project}` eligible"
            ),
            format!("/orgs/{org}/settings/environments"),
        )),
        AdmissionRefusal::NotEligible { environment } => Some((
            format!(
                "`{project}` may not deploy to environment `{environment}`: an org admin must \
                 make `{project}` eligible"
            ),
            format!("/orgs/{org}/settings/environments/{environment}"),
        )),
        AdmissionRefusal::PolicyDenied { .. }
        | AdmissionRefusal::LibraryYanked { .. }
        | AdmissionRefusal::EventField { .. }
        | AdmissionRefusal::ForgeToken { .. }
        | AdmissionRefusal::Sandbox { .. }
        | AdmissionRefusal::MissingApprovalGate { .. } => Some((
            admission_refusal_message(refusal, org, project),
            repo_page_path(org, project),
        )),
    }
}

/// The web UI's page for a repository, `/<org>/<repo>`: its Runs list shows
/// the refused Runs.
fn repo_page_path(org: &str, project: &str) -> String {
    format!(
        "/{}/{}",
        scarab_pipeline::url_path_segment(org),
        scarab_pipeline::url_path_segment(project)
    )
}

/// The `name:` a Pipeline file declares, read without compiling it, else its
/// file name: the name a Run of it would post its status under. For a file
/// that did not compile.
fn declared_pipeline_name(yaml: &str, path: &str) -> String {
    #[derive(Deserialize)]
    struct ShallowName {
        #[serde(default)]
        name: Option<String>,
    }
    serde_yaml::from_str::<ShallowName>(yaml)
        .ok()
        .and_then(|s| s.name)
        .unwrap_or_else(|| bare_pipeline_name(path))
}

/// Whether a Pipeline file that did not compile may still be meant for a
/// `kind` event: its `on:` names `kind`, or `on:` itself cannot be read.
/// A broken manual-only Pipeline does not fail a check on every push.
fn may_trigger_on(yaml: &str, kind: &str) -> bool {
    match scarab_pipeline::triggers_of(yaml) {
        Ok(on) => on.0.contains_key(kind),
        Err(_) => true,
    }
}

/// The first diagnostic of a compile error's text, on one line.
fn first_diagnostic(text: &str) -> String {
    let first = compile_errors(text)
        .into_iter()
        .next()
        .map_or_else(|| text.to_string(), |e| e.message);
    first.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// How a compiled Pipeline's trigger answers one delivery.
#[derive(Debug, PartialEq)]
enum TriggerDecision {
    /// The trigger matches: the delivery starts a Run of the Pipeline,
    /// unless a later rule (a Step's `when:`, admission) refuses it.
    Matches,
    /// The trigger does not match: the delivery starts nothing for it.
    NoMatch,
    /// The trigger's `when:` could not be decided; the text says why.
    Undecided(String),
}

/// The delivery whose Pipelines' triggers are decided: the event, its
/// trigger kind, and the forge a push's or pull request's changed paths are
/// asked of.
struct DeliveryTrigger<'a> {
    forge: &'a dyn scarab_forge::ForgePort,
    event: &'a scarab_forge::Event,
    kind: &'a str,
}

impl DeliveryTrigger<'_> {
    /// Decide `ir`'s trigger for this delivery: the one rule for a delivery
    /// that starts Runs and for one a file that does not compile stopped
    /// ([`refuse_uncompiled_delivery`]), so the two cannot answer
    /// differently.
    ///
    /// The trigger is matched first with a push's or pull request's paths
    /// not yet asked for (unknown), so a Pipeline whose trigger does not
    /// match (another kind, a false branch test) costs no request. Only a
    /// match that may have rested on the unknown paths asks (a push the
    /// compare API, ADR-0081; a pull request the files API), once per
    /// delivery (`ctx` and `paths` keep the answer for the next Pipeline,
    /// for its run-scope Step `when:`s and for the Run's note), and is
    /// decided again with the answer. Until the forge is asked,
    /// `event.changed_paths_known` is not decided either (absent from `ctx`):
    /// the first match is decided only when the `when:` gives the same answer
    /// with an unknown list (flag `false`) and with a known one (flag `true`),
    /// so `event.changed_paths_known && …` or `… == true` asks rather than
    /// deciding `false` before the answer; [`ChangedPaths::apply_to`] then
    /// sets it.
    ///
    /// [`ChangedPaths::apply_to`]: scarab_forge::ChangedPaths::apply_to
    async fn decide(
        &self,
        ir: &scarab_pipeline::PipelineIr,
        ctx: &mut serde_json::Value,
        paths: &mut scarab_forge::ChangedPaths,
    ) -> TriggerDecision {
        let kind = self.kind;
        let decide = |ctx: &serde_json::Value| match scarab_pipeline::matches_trigger(ir, kind, ctx)
        {
            Ok(true) => TriggerDecision::Matches,
            Ok(false) => TriggerDecision::NoMatch,
            Err(e) => TriggerDecision::Undecided(format!(
                "the `when:` of its `{kind}` trigger could not be decided: {e}"
            )),
        };
        let first = decide(ctx);
        if first != TriggerDecision::Matches {
            return first;
        }
        let not_fetched = matches!(
            paths,
            scarab_forge::ChangedPaths::Unknown(scarab_forge::PathsUnknown::NotFetched)
        );
        if !not_fetched || !scarab_pipeline::reads_changed_paths(ir, kind) {
            return first;
        }
        *paths = match self.event {
            scarab_forge::Event::PullRequest { repo, number, .. } => {
                pull_request_paths(self.forge, repo, *number).await
            }
            scarab_forge::Event::Push {
                repo,
                before,
                after,
                ..
            } => push_paths(self.forge, repo, before, after).await,
            _ => return first,
        };
        paths.apply_to(ctx);
        decide(ctx)
    }
}

/// A delivery in which a Pipeline file does not compile starts no Run
/// (ADR-0009), and no required check may wait on the commit for one: each
/// file that does not compile is recorded as a refused Run and fails its
/// check with its first diagnostic, and every other Pipeline this delivery
/// would have started fails its check as not run, naming the file that
/// broke the delivery (git-bug e5089fd).
///
/// "Would have started" is its trigger decided as a delivery that starts
/// Runs decides it ([`DeliveryTrigger::decide`], with the same one pull
/// request paths request): a match fails the check; a trigger that does not
/// match posts nothing, so a Pipeline kept to `main` by its `when:` gets no
/// red check on a feature branch because another file is broken; a `when:`
/// that cannot be decided fails the check, as the Pipeline may have run. A
/// file that does not compile cannot be decided: it fails its check when
/// its `on:` names the event or cannot be read ([`may_trigger_on`]).
///
/// On the webhook path (ADR-0083 §3) `compiled` holds only the Pipelines no
/// earlier try decided, and `first_broken` may be a file an earlier try
/// recorded as broken: each is decided as the first try would have decided
/// it with that file broken, `not_run` where its trigger matches and
/// `no_match` where it does not.
#[allow(clippy::too_many_arguments)] // the delivery's context beside the refusal's
async fn refuse_uncompiled_delivery(
    db: &dyn Db,
    clock: &dyn Clock,
    trigger: &DeliveryTrigger<'_>,
    compiled: &[(&String, &str, scarab_pipeline::PipelineIr, Option<RunId>)],
    broken: &[(&String, &str, String, Option<RunId>)],
    first_broken: &str,
    (ctx, paths): (&mut serde_json::Value, &mut scarab_forge::ChangedPaths),
    delivery: Option<&DeliveryRun>,
    outcome: &mut TriggerOutcome,
) {
    let (event, kind) = (trigger.event, trigger.kind);
    let Some(repo) = event.repo() else {
        return;
    };
    let target_path = repo_page_path(&repo.owner, &repo.name);
    for (path, yaml, text, replaces) in broken {
        let status = may_trigger_on(yaml, kind).then(|| {
            (
                declared_pipeline_name(yaml, path),
                first_diagnostic(text),
                target_path.clone(),
            )
        });
        let message = format!("pipeline: {text}");
        let errors = compile_errors(&message);
        let recorded = record_pipeline_refusal(
            db,
            clock,
            event,
            delivery,
            PipelineRefusal {
                path,
                outcome: scarab_engine::DeliveryOutcomeKind::Refused,
                reason_kind: scarab_engine::REASON_COMPILE,
                record: Some((message, errors)),
                status,
                replaces: replaces.clone(),
            },
        )
        .await;
        outcome.settle(path, recorded, None);
    }
    let not_run = format!("not run: {first_broken} failed to compile");
    let now = clock.now().await;
    for (path, _, ir, replaces) in compiled {
        // A `when:` that cannot be decided fails closed: the Pipeline may
        // have run. A Run a first try began matched then.
        let matched =
            replaces.is_some() || trigger.decide(ir, ctx, paths).await != TriggerDecision::NoMatch;
        let recorded = if matched {
            record_pipeline_refusal(
                db,
                clock,
                event,
                delivery,
                PipelineRefusal {
                    path,
                    outcome: scarab_engine::DeliveryOutcomeKind::NotRun,
                    reason_kind: scarab_engine::REASON_COMPILE,
                    record: None,
                    status: Some((
                        run_pipeline_name(ir, path),
                        not_run.clone(),
                        target_path.clone(),
                    )),
                    replaces: replaces.clone(),
                },
            )
            .await
        } else {
            record_quiet_outcome(
                db,
                delivery,
                path,
                scarab_engine::DeliveryOutcomeKind::NoMatch,
                None,
                now,
            )
            .await
        };
        outcome.settle(path, recorded, None);
    }
}

/// Refuse a Pipeline whose `when:` (its trigger's or a Step's) could not be
/// decided for `event`: the refused Run is recorded, the delivery body names
/// it, and its check fails on the commit. The files after it are still
/// evaluated (git-bug 2a680c8).
#[allow(clippy::too_many_arguments)] // the delivery's context beside the refusal's
async fn refuse_undecided_when(
    db: &dyn Db,
    clock: &dyn Clock,
    event: &scarab_forge::Event,
    path: &str,
    ir: &scarab_pipeline::PipelineIr,
    message: String,
    delivery: Option<&DeliveryRun>,
    replaces: Option<RunId>,
    outcome: &mut TriggerOutcome,
) {
    let Some(repo) = event.repo() else {
        return;
    };
    tracing::warn!(
        org = %repo.owner,
        project = %repo.name,
        pipeline = %path,
        trigger = event.trigger_kind().as_str(),
        "pipeline not run: {message}"
    );
    let errors = vec![CompileErrorDto::other(message.clone())];
    let recorded = record_pipeline_refusal(
        db,
        clock,
        event,
        delivery,
        PipelineRefusal {
            path,
            outcome: scarab_engine::DeliveryOutcomeKind::Refused,
            reason_kind: "when",
            record: Some((message.clone(), errors)),
            status: Some((
                run_pipeline_name(ir, path),
                format!("{path}: {message}"),
                repo_page_path(&repo.owner, &repo.name),
            )),
            replaces,
        },
    )
    .await;
    outcome.settle(
        path,
        recorded,
        Some(RefusedPipeline {
            pipeline: path.to_string(),
            environment: ir.environment.clone(),
            reason: message,
            decision_id: None,
            messages: Vec::new(),
        }),
    );
}

/// Queue a `failure` commit status on the event's commit for a pipeline
/// that `event` did not start, under the context a Run of the pipeline
/// posts under, so the check line the Run would have used resolves.
/// `description` says why (capped to what a forge accepts); `target_path`
/// is the UI page that shows it.
///
/// The idempotency key is the repository, commit, context, description and
/// the id `event` gives a Run of the pipeline ([`run_id_for`]). A
/// redelivered `run_finished` derives the same id and queues nothing new (a
/// redelivered webhook is stopped earlier, by the replay guard). Every other
/// event gets a new id, so a refusal on a commit where a later Run of the
/// pipeline has since posted its own status is posted again, and the check
/// does not keep that Run's status (git-bug e5089fd). An event with no
/// commit has nothing to post on. A failed enqueue is logged and the
/// delivery goes on.
async fn enqueue_refusal_status(
    db: &dyn Db,
    clock: &dyn Clock,
    event: &scarab_forge::Event,
    path: &str,
    pipeline_name: &str,
    description: &str,
    target_path: &str,
) {
    let now = clock.now().await;
    let Some(msg) =
        refusal_status_message(event, path, pipeline_name, description, target_path, now)
    else {
        return;
    };
    if let Err(e) = db.enqueue_outbox(&msg).await {
        let (org, project) = event.repo().map_or((String::new(), String::new()), |r| {
            (r.owner.clone(), r.name.clone())
        });
        tracing::warn!(
            org = %org,
            project = %project,
            pipeline = %path,
            error = %e,
            "queueing the refusal's commit status failed; the commit shows no status"
        );
    }
}

/// The outbox row of [`enqueue_refusal_status`]: `None` for an event with no
/// commit to post on.
fn refusal_status_message(
    event: &scarab_forge::Event,
    path: &str,
    pipeline_name: &str,
    description: &str,
    target_path: &str,
    now: Timestamp,
) -> Option<scarab_engine::OutboxMessage> {
    use sha2::{Digest, Sha256};
    let repo = event.repo()?;
    let ctx = event.context();
    let sha = ctx["event"]["sha"].as_str().filter(|s| !s.is_empty())?;
    let (org, project) = (&repo.owner, &repo.name);
    let context = status_context(Some(pipeline_name));
    let description = scarab_forge::cap_status_description(description);
    let run = run_id_for(event, path);
    let digest = Sha256::digest(format!(
        "{org}/{project}\n{sha}\n{context}\n{description}\n{}",
        run.0
    ));
    let key: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    Some(scarab_engine::OutboxMessage {
        id: scarab_engine::OutboxId(0),
        run,
        kind: REFUSAL_STATUS.to_string(),
        payload: serde_json::json!({
            "repo": { "owner": org, "name": project },
            "sha": sha,
            "context": context,
            "description": description,
            "target_path": target_path,
        }),
        idempotency_key: format!("{REFUSAL_STATUS}:{key}"),
        at: now,
    })
}

#[allow(clippy::too_many_arguments)]
async fn admit_unrecorded(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
    path: &str,
    read: PipelineRead<'_>,
    excluded: &[String],
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    claim: Option<&scarab_engine::DeliveryRunClaim>,
) -> Result<Admission, TriggerError> {
    // Both callers pass a repo-aware event (webhook events carry a repo; dispatch
    // builds a repo+ref Manual/Api event, ADR-0043).
    let repo = event
        .repo()
        .ok_or_else(|| TriggerError::Pipeline("event carries no repository".into()))?;

    let gov = match admission_before_policies(ports.governance, event, ir, repo).await? {
        Ok(gov) => gov,
        Err(refusal) => return Ok(Admission::Refused(refusal)),
    };
    // ADR-0078 §1-3: the Environment adds its approval gate (or refuses the
    // Run), and every `manual` gate is marked an Environment approval gate
    // or not — before anything below reads the Run's Steps, so the Policies
    // and the stored Run see the gate.
    let (ir, gate_requirement) = match environment_approval_ir(ir, &gov, excluded) {
        Ok(decided) => decided,
        Err((refusal, result)) => {
            // The engine's decision records the refusal in the org's decision
            // log; the Run is refused as missing-gate mode `refuse` says,
            // whatever else the decision holds.
            if let Some(policies) = ports.policies {
                let run = run_id_for(event, path);
                let now = clock.now().await;
                // Denied by the rule's own result: the refusal stays
                // `MissingApprovalGate`, not a Policy refusal.
                let _denied = consult_run_create(
                    policies,
                    &ports.links,
                    event,
                    ir,
                    path,
                    repo,
                    &gov,
                    &run,
                    None,
                    now,
                    params,
                    &serde_json::Map::new(),
                    vec![result],
                )
                .await?;
            }
            return Ok(Admission::Refused(refusal));
        }
    };
    // ADR-0086 §9: then the Fork Run approval gate, in front of every root
    // Step, so it is in front of a gate the Environment added as a root too.
    // The Policies and the stored Run see it.
    let ir = fork_run_approval_ir(db, ports.fork_run_approval, event, &repo.owner, ir).await?;
    let ir = &ir;

    // The library and credential PolicyInvariants, before any Policy is
    // consulted; the policy test runs the same ones.
    let LibraryAdmission {
        clone_url,
        tokens,
        sandbox,
        registry,
    } = match library_admission(Some(forge), ports, event, repo, ir, &gov).await? {
        Ok(admitted) => admitted,
        Err(refusal) => return Ok(Admission::Refused(refusal)),
    };
    // ADR-0076 §9: the `event` values the Pipeline's templates read, checked
    // and fixed now, before any Policy is consulted.
    let facts = match forge_token::event_facts(event, clone_url.as_deref(), ir) {
        Ok(facts) => facts,
        Err(messages) => {
            return Ok(Admission::Refused(AdmissionRefusal::EventField {
                messages,
            }))
        }
    };

    let now = clock.now().await;
    let run = run_id_for(event, path);
    let shipped_overlay_keys = scarab_executor_k8s::AuthorOverlayConfig::default();
    let admitted = AdmittedFacts {
        event: &facts,
        trusted_only: &tokens.trusted_only,
        sandbox: &sandbox.trusted,
        registry: &registry,
        cache_scope: run_cache_scope(forge, event, ir, &gov).await,
        author_overlay: ports.author_overlay.unwrap_or(&shipped_overlay_keys),
        placement: ports.placement,
    };
    // Rendered before the Policies are consulted: a key that cannot be
    // rendered refuses the Run before an allow decision naming it is
    // recorded (git-bug bbc433e).
    let concurrency_group = concurrency_group_key(ir, event, params, &admitted)?;
    // ADR-0075: the `run.create` Policies, after the Environment's ref and
    // reason checks and before anything is persisted (`persist_run_from_ir`
    // is not atomic, so a deny after it would leave a partial Run). The run
    // id is minted first so an allow decision names the Run it admitted.
    // An allow decision and the Run's first row are written in one
    // transaction where the store holds both (git-bug bbc433e), so neither
    // exists without the other; a write failure after that row ends the Run
    // Failed, and the decision still names a real Run.
    let mut run_row_written = false;
    if let Some(policies) = ports.policies {
        match consult_run_create(
            policies,
            &ports.links,
            event,
            ir,
            path,
            repo,
            &gov,
            &run,
            Some(claim),
            now,
            params,
            &facts,
            gate_requirement.into_iter().collect(),
        )
        .await?
        {
            Ok(RunRow::Written) => run_row_written = true,
            Ok(RunRow::NotWritten) => {}
            Ok(RunRow::Claimed) => return Ok(Admission::Claimed),
            Err(refusal) => return Ok(Admission::Refused(refusal)),
        }
    }
    let persisted = persist_run_from_ir(
        db,
        &run,
        run_row_written,
        claim,
        ir,
        event,
        path,
        read,
        &gov,
        excluded,
        params,
        &admitted,
        concurrency_group.as_deref(),
        now,
    )
    .await?;
    Ok(match persisted {
        Persisted::Created => Admission::Created(run),
        Persisted::Claimed => Admission::Claimed,
        Persisted::Ended => Admission::Ended(run),
    })
}

/// What the library and credential PolicyInvariants decided for a Run
/// ([`library_admission`]).
struct LibraryAdmission {
    /// The repository's clone URL ([`forge_token::repo_clone_url`]).
    clone_url: Option<String>,
    tokens: forge_token::ForgeTokenAdmission,
    sandbox: forge_token::SandboxAdmission,
    registry: forge_token::RegistryAdmission,
}

/// The fixed checks Run creation makes on a Run's Steps before any Policy
/// is consulted, in this order: a yanked library version (ADR-0076 §6),
/// which Steps may receive a forge credential (ADR-0076 §9), which may run
/// in the sandbox, and which may receive a registry credential (ADR-0018,
/// amendment of 2026-11-12). Run creation and the policy test (`scarab
/// validate --server`) both call it, so the test refuses what Run creation
/// refuses. `forge` `None` is a forge that cannot say whether it mints
/// tokens, which only refuses more. A store failure is an `Err`.
async fn library_admission(
    forge: Option<&dyn scarab_forge::ForgePort>,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
    repo: &scarab_forge::RepoRef,
    ir: &scarab_pipeline::PipelineIr,
    gov: &RunGovernance,
) -> Result<Result<LibraryAdmission, AdmissionRefusal>, TriggerError> {
    let store = |e: String| TriggerError::Db(DbError::Other(e));
    if let Some(libraries) = ports.libraries {
        let items: Vec<(String, &[scarab_pipeline::OriginEntry])> = ir
            .steps
            .iter()
            .map(|s| (format!("`{}`", s.id), s.origin.as_slice()))
            .collect();
        let messages = libraries::yank_refusals_for(libraries, &repo.owner, &items)
            .await
            .map_err(|e| store(format!("library store: {e}")))?;
        if !messages.is_empty() {
            return Ok(Err(AdmissionRefusal::LibraryYanked { messages }));
        }
    }
    let clone_url = forge_token::repo_clone_url(event, ports.connections)
        .await
        .map_err(store)?;
    let write = match gov.protection() {
        Some(p) => forge_token::WriteGovernance {
            restricts_refs: !p.unrestricted_refs(),
        },
        None => forge_token::WriteGovernance::default(),
    };
    let tokens = forge_token::forge_token_refusals(
        forge,
        ports.libraries,
        &repo.owner,
        repo,
        clone_url.as_deref(),
        ir,
        event.is_fork_code() || gov.locked_out(),
        write,
    )
    .await
    .map_err(store)?;
    if !tokens.refusals.is_empty() {
        return Ok(Err(AdmissionRefusal::ForgeToken {
            messages: tokens.refusals,
        }));
    }
    let sandbox = forge_token::sandbox_refusals(ports.libraries, &repo.owner, ir)
        .await
        .map_err(store)?;
    if !sandbox.refusals.is_empty() {
        return Ok(Err(AdmissionRefusal::Sandbox {
            messages: sandbox.refusals,
        }));
    }
    let registry = forge_token::registry_libraries(ports.libraries, &repo.owner, ir)
        .await
        .map_err(store)?;
    Ok(Ok(LibraryAdmission {
        clone_url,
        tokens,
        sandbox,
        registry,
    }))
}

/// `ir` as an Environment-governed Run stores it (ADR-0078 §1-3), decided by
/// the engine's built-in gate requirement
/// ([`gate_requirement`](scarab_policy::environment_rules::gate_requirement)).
/// Where the Environment has approvers and a Step uses its authority with no
/// `manual` gate upstream, the Environment adds one gate in front of the
/// earliest such Steps — or, in missing-gate mode `refuse`, the Run is
/// refused with the YAML to add. Then every `manual` gate is marked with
/// whether it is an Environment approval gate. An ungoverned Run is
/// returned as it is.
///
/// The rule's result, when it applies, goes into the Run's `run.create`
/// decision; a refusal carries it, so the refused Run's decision records it.
#[allow(clippy::result_large_err)]
fn environment_approval_ir(
    ir: &scarab_pipeline::PipelineIr,
    gov: &RunGovernance,
    excluded: &[String],
) -> Result<
    (
        scarab_pipeline::PipelineIr,
        Option<scarab_policy::decision::PolicyResult>,
    ),
    (AdmissionRefusal, scarab_policy::decision::PolicyResult),
> {
    let RunGovernance::Governed { environment, .. } = gov else {
        return Ok((ir.clone(), None));
    };
    let decided = scarab_policy::environment_rules::gate_requirement(
        ir,
        environment,
        gov.protection(),
        excluded,
    );
    match (decided.refusal, decided.result) {
        (Some(message), Some(result)) => Err((
            AdmissionRefusal::MissingApprovalGate {
                messages: vec![message],
            },
            result,
        )),
        (_, result) => {
            if let Some(scarab_policy::decision::PolicyOutcome::GateAdded { gate, fronts }) =
                result.as_ref().map(|r| &r.outcome)
            {
                tracing::info!(
                    environment = %environment,
                    gate = %gate,
                    fronts = ?fronts,
                    "the Environment added its approval gate to the Run"
                );
            }
            Ok((decided.ir, result))
        }
    }
}

/// Was the Run `trail` describes started by an app acting for someone, such
/// as an agent (ADR-0086 §9, Fork Run approval's `agent_started`)? `trail`
/// is the DelegationTrail Run creation records as the Run's origin
/// (`runs.origin_via`); `None` when no PrincipalToken started the Run (a
/// session, a forge event).
///
/// A Run an agent starts through a Plugin's delegated call (a
/// DelegatedCallerHandle, PluginApi) counts too: its trail names the Plugin
/// installation (`plugin_installation`), whatever the token's kind.
///
/// Fails closed: an `oauth` token counts, and so does a token kind this
/// binary does not know. Only an `issued` token that names no Plugin
/// installation does not.
fn started_by_an_agent(trail: Option<&scarab_forge::DelegationTrail>) -> bool {
    trail.is_some_and(|t| {
        scarab_identity::PrincipalTokenKind::parse(&t.token_kind)
            != Some(scarab_identity::PrincipalTokenKind::Issued)
            || t.plugin_installation.is_some()
    })
}

/// `ir` with the Fork Run approval gate (ADR-0086 §9) when `event` builds
/// fork code ([`trigger_is_fork_code`] on the trigger the Run records, the
/// check follow-ups and launches use) and `org`'s setting gates it: `all`
/// gates every Run of fork code, `agent_started` (the default, for an org
/// with no stored setting) one an app started ([`started_by_an_agent`]),
/// and `off` none. The gate is one `manual` gate in front of
/// every root Step, so nothing in the Run starts, its shared services
/// included, until someone with write on the repository releases it
/// ([`add_fork_run_approval_gate`](scarab_policy::fork_run_approval_gate::add_fork_run_approval_gate)).
/// It is a setting, not a Policy: no Policy adds a gate (ADR-0075). The gate
/// unlocks nothing: a released Run is still fork code, so Environment
/// secrets, registry credentials and the OIDC subject stay locked out. A
/// store that cannot answer refuses the Run: the gate is never skipped by
/// default. `store` `None` (a hand-built state): the default applies.
async fn fork_run_approval_ir(
    db: &dyn Db,
    store: Option<&dyn scarab_identity::ForkRunApprovalStore>,
    event: &scarab_forge::Event,
    org: &str,
    mut ir: scarab_pipeline::PipelineIr,
) -> Result<scarab_pipeline::PipelineIr, TriggerError> {
    if !trigger_is_fork_code(db, &event.context()["event"]).await? {
        return Ok(ir);
    }
    let setting = match store {
        Some(store) => store
            .fork_run_approval(org)
            .await
            .map_err(|e| {
                TriggerError::Db(DbError::Other(format!(
                    "fork run approval store: {e}; the Run was not created because the org's \
                     Fork Run approval setting could not be read"
                )))
            })?
            .unwrap_or_default(),
        None => scarab_identity::ForkRunApproval::default(),
    };
    if setting.gates(started_by_an_agent(event.delegation_trail())) {
        let gate = scarab_policy::fork_run_approval_gate::add_fork_run_approval_gate(
            &mut ir,
            scarab_identity::FORK_RUN_APPROVAL_SETTING_NAME,
        );
        tracing::info!(
            org,
            gate = %gate,
            setting = setting.as_str(),
            "Fork Run approval added its gate to a Run of fork code"
        );
    }
    Ok(ir)
}

/// The admission checks a Run passes before its `run.create` Policies are
/// consulted: resolve the target Environment's governance (refusing an
/// unknown Environment or an ineligible Project), then the Environment's
/// allowed refs and `require_reason`. Shared by [`admit_and_create_run`] and
/// the policy test API, so both answer for the same Run the same way.
async fn admission_before_policies(
    governance: Option<&dyn scarab_project::EnvironmentGovernanceStore>,
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
    repo: &scarab_forge::RepoRef,
) -> Result<Result<RunGovernance, AdmissionRefusal>, TriggerError> {
    // ADR-0037/0039, ADR-0071: resolve the run's governance once (a deploy
    // pipeline targets an Environment; an ordinary CI run does not) — refusing
    // an unknown Environment or an ineligible Project outright. Then reject a
    // disallowed ref at creation (enforced even without an approver gate) and
    // admit per-step privilege grants against the Project's grant.
    let gov = match resolve_governance(governance, event, ir, repo).await? {
        Ok(gov) => gov,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if let Some(p) = gov.protection() {
        // ADR-0037: match allowed_refs against the *symbolic* branch/tag ref
        // (`refs/heads/main`, `refs/tags/*`, …), NOT the immutable commit the
        // config is read at (`git_ref` above is a SHA for push/dispatch). An event
        // with no symbolic ref (cron/comment/upstream) is admitted only where no
        // layer restricts refs — fail-closed.
        if !p.admits_protection_ref(event.protection_ref().as_deref()) {
            return Ok(Err(AdmissionRefusal::RefNotAllowed));
        }

        // ADR-0057 §3: a `require_reason` environment blocks a reasonless human
        // dispatch (manual/api) at the admission gate — a third guardrail beside
        // allowed_refs/approvers. `trigger_title()` is `None` exactly when a
        // manual/api dispatch carried no non-blank reason (slice C's canonical
        // empty-reason signal); push/PR/tag/release/cron/upstream are exempt via
        // `is_human_dispatch == false`. Unlike a disallowed ref (a refusal the
        // webhook path skips), a missing reason is an answerable request —
        // surface it fail-closed with a clear diagnostic (like a missing approval).
        let is_human_dispatch = matches!(
            event.trigger_kind(),
            scarab_forge::TriggerKind::Manual | scarab_forge::TriggerKind::Api
        );
        if let Err(violations) = p.admits_reason(is_human_dispatch, event.trigger_title().is_some())
        {
            return Err(TriggerError::ReasonRequired(violations.join("; ")));
        }
    }
    Ok(Ok(gov))
}

/// A PolicyStore failure: refuse the Run (fail closed) rather than admit it
/// unchecked. A 500 on the webhook and dispatch paths, like a governance
/// store failure.
fn policy_store_err(e: scarab_policy::store::PolicyStoreError) -> TriggerError {
    TriggerError::Db(DbError::Other(format!(
        "policy store: {e}; the Run was not created because its Policies could not be checked"
    )))
}

/// The `run.create` trigger of `event` (ADR-0075 §2). For a manual or API
/// dispatch the actor is the authenticated Principal's handle (the dispatch
/// handler passes `principal.handle()`, ADR-0080 §4), so it is both
/// `trigger.principal` and the input's `principal`, with the id beside each. A webhook actor is a forge login: its `principal`
/// is `linked`, the Principal its immutable account id is pinned to through
/// identity links (ADR-0069, [`ActorLinks::principal_of`]), or none.
fn run_create_trigger(
    event: &scarab_forge::Event,
    linked: Option<policy_checkpoints::Named>,
) -> (
    scarab_policy::run_create::Trigger,
    Option<policy_checkpoints::Named>,
) {
    use scarab_forge::{Event, TriggerKind as F};
    use scarab_policy::run_create::TriggerKind as P;
    let kind = match event.trigger_kind() {
        F::Push => P::Push,
        F::PullRequest => P::PullRequest,
        F::Tag => P::Tag,
        F::Release => P::Release,
        F::Comment => P::Comment,
        F::Cron => P::Cron,
        F::Manual => P::Manual,
        F::Api => P::Api,
        F::Upstream => P::Upstream,
    };
    let sha = match event {
        Event::Push { after, .. } => Some(after.clone()),
        Event::PullRequest { head, .. } => Some(head.clone()),
        Event::Manual { sha, .. } | Event::Api { sha, .. } | Event::Upstream { sha, .. } => {
            Some(sha.clone())
        }
        _ => None,
    }
    .filter(|s| !s.is_empty());
    let (principal, reason) = match event {
        Event::Manual { reason, .. } | Event::Api { reason, .. } => (
            linked,
            reason
                .clone()
                .filter(|r| !r.trim().is_empty())
                .map(scarab_policy::schema::FreeText),
        ),
        _ => (linked, None),
    };
    let trigger = scarab_policy::run_create::Trigger {
        kind,
        r#ref: event.protection_ref(),
        sha,
        fork: event.is_fork_code(),
        actor: event.actor().map(str::to_string),
        principal: principal.as_ref().map(|p| p.handle.clone()),
        principal_id: principal.as_ref().map(|p| p.id.clone()),
        reason,
    };
    (trigger, principal)
}

/// What a `run.create` consultation of `event` knows besides the Pipeline,
/// and what the Policies' `match` is evaluated against (ADR-0075 §2). The
/// facts are an `Err` when `now_ms` is out of range. Shared by admission
/// and the policy test API.
fn run_create_facts(
    event: &scarab_forge::Event,
    linked: Option<policy_checkpoints::Named>,
    path: &str,
    repo: &scarab_forge::RepoRef,
    gov: &RunGovernance,
    now_ms: i64,
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
) -> (
    Result<scarab_policy::run_create::RunCreateFacts, String>,
    scarab_policy::evaluate::MatchContext,
) {
    let environment = match gov {
        RunGovernance::Governed { environment, .. } => Some(environment.clone()),
        RunGovernance::Ungoverned => None,
    };
    let (trigger, principal) = run_create_trigger(event, linked);
    let ctx = scarab_policy::evaluate::MatchContext {
        project: repo.name.clone(),
        environment: environment.clone(),
        trigger_kind: trigger.kind,
    };
    let facts = scarab_policy::schema::Timestamp::from_unix_millis(now_ms)
        .ok_or_else(|| format!("the time {now_ms} is out of range"))
        .map(|time| scarab_policy::run_create::RunCreateFacts {
            org: repo.owner.clone(),
            project: repo.name.clone(),
            trigger,
            pipeline_path: path.to_string(),
            environment,
            principal: principal.as_ref().map(|p| p.handle.clone()),
            principal_id: principal.map(|p| p.id),
            time,
            params: params.cloned().unwrap_or_default(),
            event: serde_json::Map::new(),
        });
    (facts, ctx)
}

/// The `run.create` input of `ir`, as a PolicyDecision records it; an `Err`
/// names the list or string cap the Run does not fit. CPU work: call it off
/// the async workers.
fn run_create_input(
    ir: &scarab_pipeline::PipelineIr,
    facts: scarab_policy::run_create::RunCreateFacts,
) -> Result<serde_json::Value, String> {
    scarab_policy::run_create::input_value(ir, facts).map_err(|e| e.to_string())
}

/// Consults the `run.create` Policies of `repo`'s org and Project for a
/// compiled Pipeline about to become Run `run` (ADR-0075 §2, §7, §9).
///
/// - No Policy at `run.create` and no plugin gate: nothing is evaluated or
///   recorded. A plugin gate is denied by the closed plugin default
///   ([`plugins_closed_default`](scarab_policy::evaluate::plugins_closed_default))
///   unless an org-level, enforced `plugins_allowed` setting lists it.
/// - Otherwise the decision is recorded: an allow with `run`, a deny with no
///   Run (the org's decision log). With `creates_run`, an allow is recorded
///   with the Run's first row where the store can (git-bug bbc433e); the
///   result says whether that row was written. A deny is an
///   [`AdmissionRefusal::PolicyDenied`] whose messages name their Policy.
/// - A stored Policy that no longer compiles denies when enforced and
///   matched ([`evaluate_stored`](scarab_policy::evaluate::evaluate_stored)).
/// - A Run over an input list or string cap cannot be checked: it is
///   refused, naming the cap, when an enforced Policy matches it, and
///   admitted otherwise. The plugin default reads the gates from `ir`, so it
///   denies an unlisted plugin gate either way.
/// - A store failure (loading or recording) is an error: no Run.
/// - `builtins` are the results of the engine's built-in Environment rules
///   for this Run ([`environment_approval_ir`]). When there is one, the
///   decision is made and recorded even with no Policy stored.
#[allow(clippy::too_many_arguments)]
async fn consult_run_create(
    policies: &dyn scarab_policy::store::PolicyStore,
    links: &ActorLinks<'_>,
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
    path: &str,
    repo: &scarab_forge::RepoRef,
    gov: &RunGovernance,
    run: &RunId,
    creates_run: Option<Option<&scarab_engine::DeliveryRunClaim>>,
    now: scarab_engine::Timestamp,
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    event_facts: &serde_json::Map<String, serde_json::Value>,
    builtins: Vec<scarab_policy::decision::PolicyResult>,
) -> Result<Result<RunRow, AdmissionRefusal>, TriggerError> {
    use scarab_policy::evaluate::evaluate_with_builtins;
    use scarab_policy::policy::Checkpoint;
    use scarab_policy::run_create;

    let stored = policies
        .effective(&repo.owner, Some(&repo.name), Checkpoint::RunCreate)
        .await
        .map_err(policy_store_err)?;
    // A plugin gate is consulted with no Policy stored: the closed plugin
    // default denies it until an org lists the plugin (ADR-0075 §7). So is
    // a Run a built-in Environment rule applies to (ADR-0078 §6).
    if stored.is_empty() && !run_create::has_plugin_gate(ir) && builtins.is_empty() {
        return Ok(Ok(RunRow::NotWritten));
    }

    let linked = links.principal_of(event, repo).await?;
    let (facts, ctx) = run_create_facts(event, linked, path, repo, gov, now.0, params);
    let facts = facts.map(|mut f| {
        f.event = event_facts.clone();
        f
    });
    // Building the input and evaluating it are CPU work; both run off the
    // async workers. The Run-level caps are checked here first, so a Run
    // that cannot be checked is not copied to get there.
    let job = facts.and_then(|facts| {
        run_create::check_run_caps(ir)
            .map(|()| (ir.clone(), facts))
            .map_err(|e| e.to_string())
    });
    let plugin_gates = run_create::plugin_gates(ir);
    let decision = tokio::task::spawn_blocking(move || {
        let input = job.and_then(|(ir, facts)| run_create_input(&ir, facts));
        evaluate_with_builtins(
            Checkpoint::RunCreate,
            run_create::SCHEMA_VERSION,
            input.as_ref().map_err(String::as_str),
            Some(&plugin_gates),
            &ctx,
            &stored,
            builtins,
        )
    })
    .await
    .map_err(|e| policy_store_err(scarab_policy::store::PolicyStoreError::Store(e.to_string())))?;

    let denied = decision.is_denied();
    // Each message with the Policy it came from, for the refusal.
    let messages = decision.attributed_messages();
    let record = scarab_policy::store::DecisionRecord {
        id: Uuid::now_v7().to_string(),
        org: repo.owner.clone(),
        project: Some(repo.name.clone()),
        run_id: (!denied).then(|| run.0.clone()),
        step_id: None,
        attempt: None,
        decision,
        at: now.0,
    };
    if let (false, Some(claim)) = (denied, creates_run) {
        let row = scarab_policy::store::RunCreationRow {
            run_id: run.0.clone(),
            ir_version: ir.ir_version,
            event_schema_version: EVENT_VERSION,
            created_at: now.0,
            delivery: claim.map(|c| scarab_policy::store::RunCreationDelivery {
                connection_id: c.key.connection_id.clone(),
                delivery_id: c.key.delivery_id.clone(),
                pipeline: c.key.pipeline.clone(),
                forge: c.key.forge.clone(),
                replaces: c.replaces.as_ref().map(|r| r.0.clone()),
            }),
        };
        return match policies.record_run_create_decision(&record, &row).await {
            Ok((_, true)) => Ok(Ok(RunRow::Written)),
            Ok((_, false)) => Ok(Ok(RunRow::NotWritten)),
            Err(scarab_policy::store::PolicyStoreError::DeliveryClaimed) => Ok(Ok(RunRow::Claimed)),
            Err(e) => Err(policy_store_err(e)),
        };
    }
    let decision_id = policies
        .record_decision(&record)
        .await
        .map_err(policy_store_err)?;
    if denied {
        return Ok(Err(AdmissionRefusal::PolicyDenied {
            decision_id,
            messages,
        }));
    }
    Ok(Ok(RunRow::NotWritten))
}

/// What [`consult_run_create`] did with the Run's first row.
enum RunRow {
    /// Written with the allow decision.
    Written,
    /// Not written: the caller writes it.
    NotWritten,
    /// The webhook path: another try recorded the delivery outcome first,
    /// and nothing was written (ADR-0083 §2).
    Claimed,
}

/// Which trigger a dispatch opts into: a human [`Manual`](DispatchKind::Manual)
/// dispatch (the default) or its programmatic [`Api`](DispatchKind::Api) sibling.
/// The named pipeline must declare the matching `on:` trigger to
/// be dispatchable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DispatchKind {
    #[default]
    Manual,
    Api,
}

impl DispatchKind {
    fn trigger_kind(self) -> scarab_forge::TriggerKind {
        match self {
            DispatchKind::Manual => scarab_forge::TriggerKind::Manual,
            DispatchKind::Api => scarab_forge::TriggerKind::Api,
        }
    }

    /// Build the repo+ref-aware dispatch event (ADR-0043). Mirrors a push: `r#ref`
    /// is the **symbolic** dispatch ref (canonicalized, used for `allowed_refs`
    /// matching, ADR-0037), `sha` the **resolved commit** the config is read at and
    /// the Run pins to.
    #[allow(clippy::too_many_arguments)] // the event's fields, one each
    fn into_event(
        self,
        actor: String,
        repo: scarab_forge::RepoRef,
        r#ref: String,
        sha: String,
        reason: Option<String>,
        fork: bool,
        via: Option<scarab_forge::DelegationTrail>,
    ) -> scarab_forge::Event {
        match self {
            DispatchKind::Manual => scarab_forge::Event::Manual {
                actor,
                repo,
                r#ref,
                sha,
                fork,
                reason,
                via,
            },
            DispatchKind::Api => scarab_forge::Event::Api {
                actor,
                repo,
                r#ref,
                sha,
                fork,
                reason,
                via,
            },
        }
    }
}

/// The engine's DelegationTrail as the forge event carries it (the two crates
/// each hold a copy; ADR-0086 §6).
fn forge_delegation_trail(via: &scarab_engine::DelegationTrail) -> scarab_forge::DelegationTrail {
    scarab_forge::DelegationTrail {
        token_id: via.token_id.clone(),
        token_kind: via.token_kind.clone(),
        oauth_client: via.oauth_client.clone(),
        plugin_installation: via.plugin_installation.clone(),
    }
}

/// The forge event's DelegationTrail as the engine records it.
fn engine_delegation_trail(via: &scarab_forge::DelegationTrail) -> scarab_engine::DelegationTrail {
    scarab_engine::DelegationTrail {
        token_id: via.token_id.clone(),
        token_kind: via.token_kind.clone(),
        oauth_client: via.oauth_client.clone(),
        plugin_installation: via.plugin_installation.clone(),
    }
}

/// Error dispatching a named pipeline (ADR-0043 "World B"). Distinct from
/// [`TriggerError`] so the HTTP layer can map each cause to a precise status and
/// a caller-facing, fail-closed message; a dispatch creates **no** run on any
/// error.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error(transparent)]
    Forge(scarab_forge::ForgeError),
    /// The forge could not say whether the resolved commit is fork code
    /// (ADR-0086 §9). Refused: a dispatch is never trusted by default.
    #[error("could not tell whether the commit is fork code: {0}")]
    ForkCheck(scarab_forge::ForgeError),
    /// A bare ref name that is both a branch and a tag of the repository.
    /// Refused rather than guessed: the recorded ref decides which
    /// Environment `allowed_refs` admit the Run.
    #[error(
        "`{0}` is both a branch and a tag of this repository: pass `refs/heads/{0}` or \
         `refs/tags/{0}`"
    )]
    AmbiguousRef(String),
    /// A `refs/heads/…` or `refs/tags/…` ref the repository does not have.
    #[error("the repository has no `{0}`; pass an existing branch or tag")]
    RefNotFound(String),
    /// No `.scarab` pipeline by that name exists at the resolved commit.
    #[error("no pipeline `{0}` found at the requested ref")]
    PipelineNotFound(String),
    #[error("config is not valid UTF-8")]
    NotUtf8,
    #[error("pipeline: {0}")]
    Pipeline(String),
    /// The pipeline does not opt into this dispatch trigger — no matching
    /// `on: manual` / `on: api` (ADR-0043 §4). Not dispatchable, fail-closed.
    #[error("pipeline `{pipeline}` is not dispatchable: it declares no matching `on: {kind}`")]
    NotDispatchable {
        pipeline: String,
        kind: &'static str,
    },
    /// A supplied launch parameter failed coercion/validation (ADR-0043 §6). The
    /// inner error carries the per-parameter detail the form renders.
    #[error("invalid launch parameters: {0}")]
    Params(scarab_pipeline::PipelineError),
    /// The dispatch ref is not permitted by the target Environment's allowed-refs
    /// (ADR-0043 §6) — the same guardrail a webhook deploy hits, fail-closed.
    #[error("ref `{0}` is not allowed to deploy to this environment")]
    RefNotAllowed(String),
    /// A target Environment requires a reason for human dispatches (ADR-0057 §3)
    /// and none was supplied — the same admission guardrail a `require_reason`
    /// environment applies, fail-closed. Surfaces the violation to the dispatcher.
    #[error("{0}")]
    ReasonRequired(String),
    /// The pipeline names an Environment its Org does not have (ADR-0071
    /// §10) — fail-closed; the message says who can fix it.
    #[error("{}", unknown_environment_message(.org, .project, .environment))]
    UnknownEnvironment {
        org: String,
        project: String,
        environment: String,
    },
    /// The Environment does not admit this Project (ADR-0071 §2) —
    /// fail-closed; the message says who can fix it.
    #[error("{}", not_eligible_message(.org, .project, .environment))]
    NotEligible {
        org: String,
        project: String,
        environment: String,
    },
    /// A `run.create` Policy denied the Run (ADR-0075) — fail-closed; the
    /// message carries every deny and the recorded decision's id.
    #[error("{}", policy_denied_message(.decision_id, .messages))]
    PolicyDenied {
        decision_id: String,
        messages: Vec<String>,
    },
    /// The Run uses a yanked library version (ADR-0076 §6).
    #[error("{}", library_yanked_message(.0))]
    LibraryYanked(Vec<String>),
    /// The Pipeline reads an `event` field the dispatch cannot give it
    /// (ADR-0076 §9).
    #[error("{}", event_field_message(.0))]
    EventField(Vec<String>),
    /// A Step asks for a forge credential it may not have (ADR-0076 §9).
    #[error("{}", forge_token_message(.0))]
    ForgeToken(Vec<String>),
    /// A Step asks for a sandbox its library is not trusted for (ADR-0018,
    /// amendment of 2026-11-12).
    #[error("{}", sandbox_message(.0))]
    Sandbox(Vec<String>),
    /// Steps use the Environment's authority with no `manual` gate upstream,
    /// and the Environment refuses such a Run (ADR-0078 §3).
    #[error("{}", .0.join("; "))]
    MissingApprovalGate(Vec<String>),
    #[error(transparent)]
    Db(DbError),
}

/// The actionable text for an eligibility refusal (ADR-0071 §2, §10): what
/// is missing and who can fix it — an org admin, since only an
/// Environment's admin may change who deploys into it (§7).
fn admission_refusal_message(refusal: &AdmissionRefusal, org: &str, project: &str) -> String {
    match refusal {
        AdmissionRefusal::UnknownEnvironment { environment } => {
            unknown_environment_message(org, project, environment)
        }
        AdmissionRefusal::NotEligible { environment } => {
            not_eligible_message(org, project, environment)
        }
        AdmissionRefusal::RefNotAllowed => {
            "the ref is not allowed to deploy to this environment".to_string()
        }
        AdmissionRefusal::PolicyDenied {
            decision_id,
            messages,
        } => policy_denied_message(decision_id, messages),
        AdmissionRefusal::LibraryYanked { messages } => library_yanked_message(messages),
        AdmissionRefusal::EventField { messages } => event_field_message(messages),
        AdmissionRefusal::ForgeToken { messages } => forge_token_message(messages),
        AdmissionRefusal::Sandbox { messages } => sandbox_message(messages),
        AdmissionRefusal::MissingApprovalGate { messages } => messages.join("; "),
    }
}

fn event_field_message(messages: &[String]) -> String {
    format!(
        "this Run reads a trigger value it cannot use: {}",
        messages.join("; ")
    )
}

fn forge_token_message(messages: &[String]) -> String {
    format!(
        "this Run asks for a forge credential it may not have: {}",
        messages.join("; ")
    )
}

fn sandbox_message(messages: &[String]) -> String {
    format!(
        "this Run asks for a sandbox it may not have: {}",
        messages.join("; ")
    )
}

fn library_yanked_message(messages: &[String]) -> String {
    format!("this Run uses a yanked library: {}", messages.join("; "))
}

fn policy_denied_message(decision_id: &str, messages: &[String]) -> String {
    format!(
        "a run.create Policy refused this Run (decision {decision_id}): {}",
        messages.join("; ")
    )
}

fn unknown_environment_message(org: &str, project: &str, environment: &str) -> String {
    format!(
        "environment `{environment}` does not exist in org `{org}`: an org admin must create \
         it and make `{project}` eligible for `{environment}` (ADR-0071)"
    )
}

fn not_eligible_message(org: &str, project: &str, environment: &str) -> String {
    format!(
        "project `{project}` may not deploy to environment `{environment}` in org `{org}`: an \
         org admin must make `{project}` eligible for `{environment}` (ADR-0071)"
    )
}

impl From<TriggerError> for DispatchError {
    fn from(e: TriggerError) -> Self {
        match e {
            TriggerError::Forge(f) => DispatchError::Forge(f),
            TriggerError::Pipeline(m) => DispatchError::Pipeline(m),
            TriggerError::NotUtf8 => DispatchError::NotUtf8,
            TriggerError::ReasonRequired(m) => DispatchError::ReasonRequired(m),
            TriggerError::Db(d) => DispatchError::Db(d),
        }
    }
}

/// What a dispatch's typed ref resolved to ([`resolve_dispatch_ref`]).
struct DispatchRef {
    /// The symbolic ref the Run records, which `allowed_refs` matches.
    sym: String,
    /// The commit the Run runs.
    sha: String,
    /// `sha` was read from the branch or tag `sym` names, so that ref names
    /// the commit and the dispatch is the repository's own code (ADR-0086
    /// §9) without asking the forge again.
    named: bool,
}

/// The symbolic ref a dispatch records, for Environment `allowed_refs`
/// matching (ADR-0037), and the commit it runs, from the ref the caller
/// typed, trimmed as [`dispatch_is_fork_code`] trims it:
/// - `HEAD` → the default branch the forge reports, `refs/heads/<name>`, at
///   that branch's commit;
/// - `refs/heads/<name>` or `refs/tags/<name>` → taken verbatim, at the
///   commit that branch or tag points at; one the repository does not have
///   is refused ([`DispatchError::RefNotFound`]);
/// - any other fully-qualified ref (`refs/pull/…`) → taken verbatim, at the
///   commit the forge resolves it to;
/// - a 40-char lowercase-hex string (a raw commit SHA) → taken verbatim, so it
///   does not match a branch glob;
/// - a bare name → the kind of ref that has the name: `refs/heads/<name>` for
///   a branch, `refs/tags/<name>` for a tag, at that ref's commit. A name that
///   is both is refused ([`DispatchError::AmbiguousRef`]). A name that is
///   neither (a short SHA, `pull/7/head`) records the commit the forge
///   resolves it to, which matches no branch or tag glob.
///
/// A forge error during a branch or tag lookup refuses the dispatch. The
/// recorded ref and the commit always come from the same ref: before this,
/// a bare name was recorded as a branch whatever the forge resolved it to,
/// so a tag named `release/x` passed `allowed_refs` for
/// `refs/heads/release/*`.
async fn resolve_dispatch_ref(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    typed: &str,
) -> Result<DispatchRef, DispatchError> {
    use scarab_forge::RefKind;
    let typed = typed.trim();
    let lookup = |kind: RefKind, name: String| async move {
        forge
            .ref_commit(repo, kind, &name)
            .await
            .map_err(DispatchError::Forge)
    };
    let named = |sym: String, sha: String| DispatchRef {
        sym,
        sha,
        named: true,
    };
    if typed == "HEAD" {
        let branch = forge
            .default_branch(repo)
            .await
            .map_err(DispatchError::Forge)?;
        let sha = lookup(RefKind::Branch, branch.clone())
            .await?
            .ok_or_else(|| {
                DispatchError::Forge(scarab_forge::ForgeError::NotFound(format!(
                    "the default branch `{branch}`"
                )))
            })?;
        return Ok(named(format!("refs/heads/{branch}"), sha));
    }
    let qualified = [
        ("refs/heads/", RefKind::Branch),
        ("refs/tags/", RefKind::Tag),
    ]
    .into_iter()
    .find_map(|(prefix, kind)| typed.strip_prefix(prefix).map(|name| (kind, name)));
    if let Some((kind, name)) = qualified {
        return match lookup(kind, name.to_string()).await? {
            Some(sha) => Ok(named(typed.to_string(), sha)),
            None => Err(DispatchError::RefNotFound(typed.to_string())),
        };
    }
    let is_raw_sha = typed.len() == 40
        && typed
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    let sym = if typed.starts_with("refs/") || is_raw_sha {
        Some(typed.to_string())
    } else {
        let branch = lookup(RefKind::Branch, typed.to_string()).await?;
        let tag = lookup(RefKind::Tag, typed.to_string()).await?;
        match (branch, tag) {
            (Some(_), Some(_)) => return Err(DispatchError::AmbiguousRef(typed.to_string())),
            (Some(sha), None) => return Ok(named(format!("refs/heads/{typed}"), sha)),
            (None, Some(sha)) => return Ok(named(format!("refs/tags/{typed}"), sha)),
            // Recorded as the commit itself, below.
            (None, None) => None,
        }
    };
    let sha = forge
        .latest_commit(repo, typed)
        .await
        .map_err(DispatchError::Forge)?
        .sha;
    Ok(DispatchRef {
        sym: sym.unwrap_or_else(|| sha.clone()),
        sha,
        named: false,
    })
}

/// Whether a dispatch's resolved commit is **fork code** (ADR-0086 §9).
///
/// Decided on the commit the forge resolved, never on the spelling the caller
/// typed, because a forge resolves many spellings (a short or upper-case SHA,
/// `pull/5/head`, `refs/pull/5/merge`) to a commit. The commit is the
/// repository's own code only when:
///
/// - the typed ref names a branch or tag of the repository (`main`,
///   `refs/heads/main`, `refs/tags/v1`, or `HEAD` for the default branch) and
///   the forge lists that branch or tag at this commit; or
/// - it is `refs/pull/<n>/head`, the forge says pull request `n`'s head is a
///   branch of this repository at this commit, and that branch is listed there
///   (an AGit pull request has no such branch).
///
/// Everything else is fork code: another repository's pull request, any other
/// `refs/…` ref, a SHA no branch or tag names. A forge error is returned, so
/// the dispatch is refused rather than trusted.
pub async fn dispatch_is_fork_code(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    typed_ref: &str,
    sha: &str,
) -> Result<bool, scarab_forge::ForgeError> {
    use scarab_forge::RefKind;
    let typed = typed_ref.trim();
    if let Some(number) = typed
        .strip_prefix("refs/pull/")
        .and_then(|rest| rest.strip_suffix("/head"))
        .and_then(|n| n.parse::<u64>().ok())
    {
        let origin = forge.pull_request_origin(repo, number).await?;
        if !origin.same_repository
            || origin.head_sha != sha
            || !scarab_forge::pull_request_head_is_branch(&origin.head_branch)
        {
            return Ok(true);
        }
        let named =
            ref_names_commit(forge, repo, &origin.head_branch, Some(RefKind::Branch), sha).await?;
        return Ok(!named);
    }
    let (name, kind) = if typed == "HEAD" {
        (forge.default_branch(repo).await?, Some(RefKind::Branch))
    } else if let Some(branch) = typed.strip_prefix("refs/heads/") {
        (branch.to_string(), Some(RefKind::Branch))
    } else if let Some(tag) = typed.strip_prefix("refs/tags/") {
        (tag.to_string(), Some(RefKind::Tag))
    } else if typed.starts_with("refs/") || typed.is_empty() {
        return Ok(true);
    } else {
        (typed.to_string(), None)
    };
    Ok(!ref_names_commit(forge, repo, &name, kind, sha).await?)
}

/// Whether the branch or tag called exactly `name` (of `kind`, when given)
/// points at `sha`. One single-ref lookup per kind asked
/// ([`ForgePort::ref_commit`](scarab_forge::ForgePort::ref_commit)): the
/// branch first, then the tag, when `kind` is not given.
async fn ref_names_commit(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    name: &str,
    kind: Option<scarab_forge::RefKind>,
    sha: &str,
) -> Result<bool, scarab_forge::ForgeError> {
    use scarab_forge::RefKind;
    let kinds = match kind {
        Some(kind) => vec![kind],
        None => vec![RefKind::Branch, RefKind::Tag],
    };
    for kind in kinds {
        if forge.ref_commit(repo, kind, name).await?.as_deref() == Some(sha) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Candidate `.scarab` paths a dispatch `pipeline` identifier resolves to. A full
/// `.scarab/**.yaml`/`.yml` path (or any path containing `/`) is taken verbatim;
/// a bare name maps to `.scarab/<name>.yaml` then `.yml`.
fn dispatch_candidate_paths(pipeline: &str) -> Vec<String> {
    if pipeline.contains('/') || is_pipeline_file(pipeline) {
        vec![pipeline.to_string()]
    } else {
        vec![
            format!("{CONFIG_DIR}/{pipeline}.yaml"),
            format!("{CONFIG_DIR}/{pipeline}.yml"),
        ]
    }
}

/// Read the authored YAML of a named pipeline at a resolved commit, trying each
/// [`dispatch_candidate_paths`] candidate in turn. Returns the `(path, yaml)`
/// that resolved, or [`DispatchError::PipelineNotFound`] if no candidate exists
/// at `sha`. Shared by [`dispatch_run`] (before compile+admit) and the interface
/// describe endpoint (before compile-for-interface) so both address a pipeline
/// identically (a bare name or a full `.scarab/*.yaml` path).
async fn read_named_pipeline(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    sha: &str,
    pipeline: &str,
) -> Result<(String, String), DispatchError> {
    for candidate in dispatch_candidate_paths(pipeline) {
        match forge.read_file_at_ref(repo, sha, &candidate).await {
            Ok(bytes) => {
                let yaml = String::from_utf8(bytes).map_err(|_| DispatchError::NotUtf8)?;
                return Ok((candidate, yaml));
            }
            Err(scarab_forge::ForgeError::Api(_) | scarab_forge::ForgeError::NotFound(_)) => {
                continue
            }
            Err(e) => return Err(DispatchError::Forge(e)),
        }
    }
    Err(DispatchError::PipelineNotFound(pipeline.to_string()))
}

/// Dispatch a single named pipeline at a repo + ref — the manual/api trigger
/// path (ADR-0043 "World B"), the sibling of [`trigger_run_from_event`]. Both
/// share the read-at-ref → compile ([`prefetch_libs_and_compile`]) and
/// admission → create ([`admit_and_create_run`]) primitives, so a dispatched
/// deploy inherits Environment governance identically to a webhook deploy.
///
/// The flow: resolve `ref` to a concrete commit SHA (`forge.latest_commit`),
/// read and compile the **named** pipeline at that SHA (the Run pins to it,
/// reproducible and self-describing per ADR-0022), require the compiled pipeline
/// to opt in via a matching `on: manual` / `on: api` (else
/// [`DispatchError::NotDispatchable`]), resolve the supplied `params` against the
/// declared interface **fail-closed** before any run exists (else
/// [`DispatchError::Params`]), then create the run through the shared admission
/// path, freezing the resolved params on it.
///
/// A dispatch is a *trigger, never authority* (§6): there is no gate-bypass — a
/// disallowed ref, a missing approver, a wait timer all bite exactly as they
/// would on a webhook deploy.
#[allow(clippy::too_many_arguments)] // the dispatch coordinates are irreducible
pub async fn dispatch_run(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    actor: String,
    repo: scarab_forge::RepoRef,
    r#ref: String,
    pipeline: String,
    params: std::collections::BTreeMap<String, serde_json::Value>,
    kind: DispatchKind,
    reason: Option<String>,
) -> Result<RunId, DispatchError> {
    dispatch_run_via(
        forge, db, clock, ports, actor, repo, r#ref, pipeline, params, kind, reason, None,
    )
    .await
}

/// [`dispatch_run`], recording `via`, how the dispatch arrived when a
/// PrincipalToken made it (ADR-0086 §6), on the dispatch event and the Run.
#[allow(clippy::too_many_arguments)] // the dispatch coordinates are irreducible
pub async fn dispatch_run_via(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    actor: String,
    repo: scarab_forge::RepoRef,
    r#ref: String,
    pipeline: String,
    params: std::collections::BTreeMap<String, serde_json::Value>,
    kind: DispatchKind,
    reason: Option<String>,
    via: Option<scarab_engine::DelegationTrail>,
) -> Result<RunId, DispatchError> {
    // Resolve the dispatch ref to the symbolic ref the Run records and a
    // concrete commit, both from the same ref — the form and the run see
    // byte-identical config (no branch-moved skew), and the Run is
    // reproducible (ADR-0043 §4). Config is read and pinned at the commit,
    // while allowed_refs (ADR-0037) matches the symbolic ref.
    let DispatchRef { sym, sha, named } = resolve_dispatch_ref(forge, &repo, &r#ref).await?;
    // The pinned commit reaches `git fetch` in the clone container as an
    // argument; a forge answer that is not a hex SHA never becomes a Run.
    if !scarab_forge::is_commit_sha(&sha) {
        return Err(DispatchError::Forge(scarab_forge::ForgeError::Api(
            "the forge resolved the ref to a value that is not a commit SHA".into(),
        )));
    }
    let dispatched_sha = sha.clone();
    // Fork code (ADR-0086 §9): decided on the resolved commit, before anything
    // is read at it. A commit read from the branch or tag the Run records is
    // the repository's own code, as `dispatch_is_fork_code` would find with
    // the same lookup. Any other is asked about, for the ref the Run records
    // when that is a `refs/` ref, else for the typed spelling. A forge that
    // cannot answer refuses the dispatch; it is never trusted by default.
    let fork = if named {
        false
    } else {
        let fork_ref = if sym.starts_with("refs/") {
            sym.as_str()
        } else {
            r#ref.as_str()
        };
        dispatch_is_fork_code(forge, &repo, fork_ref, &sha)
            .await
            .map_err(DispatchError::ForkCheck)?
    };

    // Read the named pipeline at the resolved commit.
    let (path, yaml) = read_named_pipeline(forge, &repo, &sha, &pipeline).await?;

    // Compile at the resolved commit (transitive `invoke:` libraries pre-fetched
    // there) — the shared read-at-ref → compile primitive.
    let installed = installed_libraries(ports.libraries, ports.plugins, &repo.owner)
        .await
        .map_err(DispatchError::Db)?;
    let compiled = prefetch_libs_and_compile(forge, &repo, &sha, &yaml, &installed).await;

    // Build the repo+ref-aware event with the symbolic ref resolved above. A
    // user who dispatches a SHA gets a SHA-shaped symbolic ref, which does not
    // match a branch-scoped Environment.
    // The optional dispatch reason (ADR-0057 §3) rides the Event as the run
    // Headline. The endpoint stays dumb — accept + stamp, no requiredness check
    // (that is an Environment ProtectionRule at admission, thread D). Excluded
    // from `context()`, so it never reaches trigger-matching / interpolation.
    let event = kind.into_event(
        actor,
        repo,
        sym,
        sha,
        reason,
        fork,
        via.as_ref().map(forge_delegation_trail),
    );
    let ir = record_compile_failure(db, clock, &event, &path, compiled).await?;
    // The `when:` context: a dispatch has no changed paths, so
    // `event.changed_paths_known` reads `false` here as on a push whose list
    // is unknown.
    let ctx = event.when_context();

    // Opt-in (ADR-0043 §4): the pipeline is dispatchable only if it declares a
    // matching `on: manual` / `on: api` (a `when:` on that trigger is honoured
    // too). No opt-in ⇒ not dispatchable, fail-closed, no run.
    let dispatchable = scarab_pipeline::matches_trigger(&ir, kind.trigger_kind().as_str(), &ctx)
        .map_err(|e| DispatchError::Pipeline(e.to_string()))?;
    if !dispatchable {
        return Err(DispatchError::NotDispatchable {
            pipeline,
            kind: kind.trigger_kind().as_str(),
        });
    }

    // Validate launch parameters against the declared interface BEFORE creating
    // the run (ADR-0043 §6): coerce to declared types, apply defaults, run each
    // `validate:` predicate, reject unknown/missing — all fail-closed. A bad
    // supply creates **no** run.
    let resolved = scarab_pipeline::params::resolve_params(&ir.interface, &params)
        .map_err(DispatchError::Params)?;

    // Step-level `when:` guards, applied at creation exactly as the webhook path
    // does (ADR-0033).
    let excluded = scarab_pipeline::excluded_steps_with_params(&ir, &ctx, &resolved)
        .map_err(|e| DispatchError::Pipeline(e.to_string()))?;

    // Create the run through the shared admission path (Environment
    // eligibility and protection, privilege admission), freezing the resolved
    // params. A refusal is a fail-closed error here (the webhook path skips the
    // pipeline; a dispatch is an explicit, answerable request).
    let refusal = match admit_and_create_run(
        forge,
        db,
        clock,
        ports,
        &event,
        &ir,
        &path,
        PipelineRead {
            yaml: &yaml,
            sha: Some(&dispatched_sha),
        },
        &excluded,
        Some(&resolved),
        None,
    )
    .await?
    {
        Admission::Created(run) => {
            let kind = kind.trigger_kind();
            record_path_filter_note(
                db,
                clock,
                &run,
                &ir,
                kind.as_str(),
                &ctx,
                &event.changed_paths(),
            )
            .await;
            return Ok(run);
        }
        Admission::Refused(refusal) => refusal,
        // Only the webhook path claims a delivery outcome.
        Admission::Claimed | Admission::Ended(_) => {
            return Err(DispatchError::Db(DbError::Conflict))
        }
    };
    let repo = event
        .repo()
        .expect("a dispatch event always carries its repository");
    Err(match refusal {
        // Report the symbolic ref the launcher named (what allowed_refs is matched
        // against), not the opaque resolved commit.
        AdmissionRefusal::RefNotAllowed => DispatchError::RefNotAllowed(
            event.protection_ref().unwrap_or_else(|| config_ref(&event)),
        ),
        AdmissionRefusal::UnknownEnvironment { environment } => DispatchError::UnknownEnvironment {
            org: repo.owner.clone(),
            project: repo.name.clone(),
            environment,
        },
        AdmissionRefusal::NotEligible { environment } => DispatchError::NotEligible {
            org: repo.owner.clone(),
            project: repo.name.clone(),
            environment,
        },
        AdmissionRefusal::PolicyDenied {
            decision_id,
            messages,
        } => DispatchError::PolicyDenied {
            decision_id,
            messages,
        },
        AdmissionRefusal::LibraryYanked { messages } => DispatchError::LibraryYanked(messages),
        AdmissionRefusal::EventField { messages } => DispatchError::EventField(messages),
        AdmissionRefusal::ForgeToken { messages } => DispatchError::ForgeToken(messages),
        AdmissionRefusal::Sandbox { messages } => DispatchError::Sandbox(messages),
        AdmissionRefusal::MissingApprovalGate { messages } => {
            DispatchError::MissingApprovalGate(messages)
        }
    })
}

/// Admit a step's privilege request (ADR-0039) against the run's target
/// Environment, **fail-closed**. Returns the escalations the executor may apply,
/// or the violations (which must reject the run — never downgrade).
///
/// - No request (or a baseline one) → the restricted baseline (no grants).
/// - With an Environment → the Project's privilege grant there decides
///   ([`EnvironmentProjectPrivilegeGrant::admit_grants`]: digest whitelist,
///   fork-lockout, capability bounds); no grant decides as an empty whitelist.
/// - Without an Environment → governed grants (`add-capabilities`/`privileged`)
///   are impossible ("privileged requires an Environment"); self-service
///   `run-as-root` is still allowed (it cannot escape the sandbox).
///
/// [`EnvironmentProjectPrivilegeGrant::admit_grants`]: scarab_project::EnvironmentProjectPrivilegeGrant::admit_grants
fn admit_step_grants(
    grant_scope: PrivilegeGrantScope<'_>,
    security: Option<&scarab_pipeline::StepSecurity>,
    image: &str,
    locked_out: bool,
) -> Result<scarab_project::AdmittedGrants, Vec<String>> {
    let Some(sec) = security.filter(|s| !s.is_baseline()) else {
        return Ok(scarab_project::AdmittedGrants::default());
    };
    let req = scarab_project::GrantRequest {
        // `run_as_user: 0` is the same request as `run_as_root: true`.
        run_as_root: sec.runs_as_root(),
        add_capabilities: sec.add_capabilities.clone(),
        privileged: sec.privileged,
    };
    match grant_scope {
        Some(grant) => scarab_project::EnvironmentProjectPrivilegeGrant::admit_grants(
            grant, &req, image, locked_out,
        ),
        None if req.privileged || !req.add_capabilities.is_empty() => Err(vec![
            "governed grants (add-capabilities/privileged) require a target Environment"
                .to_string(),
        ]),
        None => Ok(scarab_project::AdmittedGrants {
            run_as_root: req.run_as_root,
            ..Default::default()
        }),
    }
}

/// Translate an authored `cache:` (ADR-0065 s1) into the launch spec's
/// [`scarab_engine::CacheConfig`]. Only the authored halves cross here —
/// `key`/`restore` are launch-time enrichment the scheduler owns.
fn cache_config(step: &scarab_pipeline::StepSpec) -> Option<scarab_engine::CacheConfig> {
    step.cache.as_ref().map(|c| scarab_engine::CacheConfig {
        dirs: c.dirs.clone(),
        key_files: c.key.clone(),
        key: None,
        restore: Vec::new(),
        fallback_key: None,
        approved: None,
    })
}

/// Admit a step's raw `k8s_overlay` (ADR-0055) against the target Environment.
/// A raw overlay carries no authority — mirroring a governed grant
/// ([`admit_step_grants`]), it is honored only where the Project's privilege
/// grant in the target Environment sets `permit_k8s_overlay` (ADR-0071 §8),
/// else the run is rejected **fail-closed**. An inline API run (no
/// Environment) therefore never gets one. A permitted overlay may still set
/// only the fields in `scarab_executor_k8s::AUTHOR_OVERLAY_FIELDS` and the
/// label, annotation and toleration keys `allowed` lists. Returns the overlay
/// to persist (or `None`).
///
/// `locked_out` is the same value the privilege grants are admitted with: a
/// fork pull request's Run, or a Run locked out of its Environment, is
/// refused any overlay before the grant is read. Its author controls the
/// Pipeline, so a permitting grant does not extend to it.
fn admit_k8s_overlay(
    grant_scope: PrivilegeGrantScope<'_>,
    overlay: Option<&serde_json::Value>,
    locked_out: bool,
    allowed: &scarab_executor_k8s::AuthorOverlayConfig,
) -> Result<Option<serde_json::Value>, Vec<String>> {
    match overlay {
        None => Ok(None),
        Some(_) if locked_out => Err(vec![
            "a fork pull request's Run (or a Run locked out of its Environment) may not use \
             `k8s_overlay`"
                .to_string(),
        ]),
        Some(o)
            if scarab_project::EnvironmentProjectPrivilegeGrant::permits_k8s_overlay(
                grant_scope.flatten(),
            ) =>
        {
            // The same allowlist the executor applies before it creates the
            // Pod (git-bug 24a3126): the author learns of a refusal here.
            let refused = scarab_executor_k8s::author_overlay_refusals(o, allowed);
            if refused.is_empty() {
                Ok(Some(o.clone()))
            } else {
                Err(refused)
            }
        }
        Some(_) => Err(vec![
            "raw `k8s_overlay` requires a target Environment that permits raw overlays for \
             this project (an org admin sets `permit_k8s_overlay` in the project's privilege \
             grant there)"
                .to_string(),
        ]),
    }
}

/// Admit one Step's privilege request ([`admit_step_grants`]), its
/// `k8s_overlay` ([`admit_k8s_overlay`]) and its `placement_profiles`
/// ([`placement_profile_refusals`]) under the Run's governance, against
/// `image` as Run creation renders it. `Err` is the refusal, naming the Step.
/// Run creation ([`write_run_from_ir`]) and the policy test
/// ([`step_privilege_refusals`]) both decide through it, so `validate
/// --server` reports what Run creation refuses.
fn admit_step_privileges(
    step: &scarab_pipeline::StepSpec,
    gov: &RunGovernance,
    image: &str,
    allowed: &scarab_executor_k8s::AuthorOverlayConfig,
    placement: Option<&scarab_executor_k8s::PlacementConfig>,
) -> Result<(scarab_project::AdmittedGrants, Option<serde_json::Value>), String> {
    let locked_out = gov.locked_out();
    let grants = admit_step_grants(
        gov.privilege_grant_scope(),
        step.security.as_ref(),
        image,
        locked_out,
    )
    .map_err(|v| {
        format!(
            "step `{}`: privilege request rejected: {}",
            step.id,
            v.join("; ")
        )
    })?;
    let overlay = admit_k8s_overlay(
        gov.privilege_grant_scope(),
        step.k8s_overlay.as_ref(),
        locked_out,
        allowed,
    )
    .map_err(|v| format!("step `{}`: {}", step.id, v.join("; ")))?;
    // A map left by a Step that was not inlined is refused when the Run is
    // written; there are no names to check here.
    if let Ok(names) = step.placement_profiles.compiled() {
        let refused = placement_profile_refusals(placement, &step.id, names, step.registry_auth);
        if !refused.is_empty() {
            return Err(refused.join("; "));
        }
    }
    Ok((grants, overlay))
}

/// What the operator's placement config refuses in a Step's
/// `placement_profiles` (RT-R2-2): a name its registry does not hold, and a
/// `registry_auth_only` profile on a Step without `registry_auth`. Each
/// message names the Step. Both come from the Pipeline file, so the Run is
/// refused when it is created instead of failing at every launch. `None`:
/// this server runs no k8s executor, and nothing is checked.
fn placement_profile_refusals(
    placement: Option<&scarab_executor_k8s::PlacementConfig>,
    step: &str,
    names: &[String],
    registry_auth: bool,
) -> Vec<String> {
    placement
        .map(|p| p.profile_refusals(step, names, registry_auth))
        .unwrap_or_default()
}

/// What [`admit_step_privileges`] refuses across `ir`'s Steps (gates launch
/// nothing and are skipped), each refusal naming its Step: the policy test
/// reports them as the refusal Run creation would make (git-bug C5).
pub(crate) fn step_privilege_refusals(
    ir: &scarab_pipeline::PipelineIr,
    gov: &RunGovernance,
    params: &std::collections::BTreeMap<String, serde_json::Value>,
    event: &serde_json::Map<String, serde_json::Value>,
    allowed: &scarab_executor_k8s::AuthorOverlayConfig,
    placement: Option<&scarab_executor_k8s::PlacementConfig>,
) -> Vec<String> {
    ir.steps
        .iter()
        .filter(|step| step.gate.is_none())
        .filter_map(|step| {
            let image = scarab_pipeline::preview_image(
                &step.image,
                step.scope.as_ref(),
                &step.matrix_values,
                params,
                event,
            );
            admit_step_privileges(step, gov, &image, allowed, placement).err()
        })
        .collect()
}

/// Durably materialize a compiled pipeline IR into a Run: store the IR on the
/// run (self-describing, ADR-0022), record RunCreated + the normalized trigger
/// on the event log, and create each step with its `needs`.
///
/// `admitted` is what admission fixed besides governance (ADR-0076 §9).
///
/// The run stays out of the scheduler's work list until every write has
/// landed ([`end_run_creation`]): a tick between two of them would launch a
/// step without its params, launch a `when:`-excluded step before it is
/// Skipped, or start the run before its concurrency group exists. A creation
/// that fails partway ends the run Failed, never schedulable.
#[allow(clippy::too_many_arguments)] // a cohesive persist routine; splitting hides the flow
async fn persist_run_from_ir(
    db: &dyn Db,
    run: &RunId,
    run_row_written: bool,
    claim: Option<&scarab_engine::DeliveryRunClaim>,
    ir: &scarab_pipeline::PipelineIr,
    event: &scarab_forge::Event,
    pipeline: &str,
    read: PipelineRead<'_>,
    gov: &RunGovernance,
    excluded: &[String],
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    admitted: &AdmittedFacts<'_>,
    concurrency_group: Option<&str>,
    now: Timestamp,
) -> Result<Persisted, TriggerError> {
    // The Run's first row may already be written, in its `run.create`
    // decision's transaction (git-bug bbc433e). Written to a database this
    // `db` does not read (stores paired differently), it is written here.
    // On the webhook path the delivery outcome is written with it
    // (ADR-0083 §2); another try's outcome leaves nothing of this Run.
    if !run_row_written || db.run_status(run).await?.is_none() {
        match claim {
            Some(claim) => {
                let written = db
                    .begin_delivery_run_creation(run, ir.ir_version, EVENT_VERSION, claim)
                    .await?;
                if let scarab_engine::OutcomeWrite::Claimed(_) = written {
                    return Ok(Persisted::Claimed);
                }
            }
            None => {
                db.begin_run_creation(run, ir.ir_version, EVENT_VERSION, now)
                    .await?
            }
        }
    }
    let written = write_run_from_ir(
        db,
        run,
        ir,
        event,
        pipeline,
        read,
        gov,
        excluded,
        params,
        admitted,
        concurrency_group,
        now,
    )
    .await;
    Ok(if end_run_creation(db, run, now, written).await? {
        Persisted::Created
    } else {
        Persisted::Ended
    })
}

/// The Pipeline file a Run is created from, as read from the forge: its
/// text and the commit it was read at (`None` when read at a symbolic ref no
/// commit was resolved for). Its path travels beside it.
#[derive(Clone, Copy)]
pub(crate) struct PipelineRead<'a> {
    pub(crate) yaml: &'a str,
    pub(crate) sha: Option<&'a str>,
}

/// What [`persist_run_from_ir`] made of the Run.
enum Persisted {
    /// Every write landed and the Run is schedulable.
    Created,
    /// The webhook path: another try recorded the delivery outcome first,
    /// and nothing of this Run was written (ADR-0083 §2).
    Claimed,
    /// The Run's first row was written, and the Run was ended or replaced
    /// before its creation finished (ADR-0083 §4).
    Ended,
}

/// The concurrency group's key for a Run of `ir`, rendered before its
/// `run.create` Policies are consulted and before any row of the Run is
/// written ([`admit_unrecorded`]).
fn concurrency_group_key(
    ir: &scarab_pipeline::PipelineIr,
    event: &scarab_forge::Event,
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    admitted: &AdmittedFacts<'_>,
) -> Result<Option<String>, TriggerError> {
    // The concurrency group's key, rendered before anything is written: the
    // group is interpolated against the run's launch inputs and its checked
    // `event` values (ADR-0076 §9: the fields a template may read, each
    // passing its check — never the raw trigger event, whose free text
    // anyone who can comment writes), so `deploy-${{ inputs.deploy_env }}`
    // resolves to a *distinct* key per environment (`deploy-staging` vs
    // `deploy-production`) rather than colliding on the literal template. A
    // `${{ … }}` that cannot be resolved fails closed — never store a literal
    // template as the slot key — and leaves no Run behind.
    Ok(match &ir.concurrency {
        Some(c) => {
            let inputs = params
                .map(|p| serde_json::Value::Object(p.clone().into_iter().collect()))
                .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
            let interp_ctx = serde_json::json!({ "inputs": inputs, "event": admitted.event });
            let group = scarab_pipeline::cel::interpolate(&c.group, &interp_ctx).map_err(|e| {
                TriggerError::Pipeline(format!("concurrency group `{}`: {e}", c.group))
            })?;
            // Tenancy scope (QA finding; git-bug 5120335): the author's group name is
            // an arbitrary string, so it is scoped to the owning repo here — at
            // construction, exactly like `supersede_key` below — as
            // `{owner}/{name}:{group}`. Without the prefix, two unrelated tenants
            // both naming their group `deploy` would share one global slot
            // (`concurrency_slots.group_key` is a global PRIMARY KEY), serializing
            // across the tenant boundary — and under `cancel-in-progress` one
            // tenant's run would cancel the other's. Untenanted runs (no repo —
            // inline dev submissions) take an `inline:` namespace instead; it can
            // never collide with a repo-scoped key because a repo prefix always
            // carries a `/` before its first `:`.
            Some(match event.repo() {
                Some(repo) => format!("{}/{}:{group}", repo.owner, repo.name),
                None => format!("inline:{group}"),
            })
        }
        None => None,
    })
}

/// End a run creation begun with [`Db::begin_run_creation`]. When every write
/// landed (`written` is `Ok`), make the run schedulable. Otherwise — or when
/// that last write fails — end the run `Failed` with the error as its reason
/// ([`scarab_engine::fail_run_creation`]), so a half-written run is never
/// scheduled and never sits `Pending` for good. The creation error is
/// returned either way.
///
/// `Ok(false)`: the run was ended (the creation sweep) or replaced by a
/// redelivery while it was being written (ADR-0083 §4), so it is not
/// created and is left as it is.
async fn end_run_creation<E>(
    db: &dyn Db,
    run: &RunId,
    now: Timestamp,
    written: Result<(), E>,
) -> Result<bool, E>
where
    E: std::fmt::Display + From<DbError>,
{
    let ended = match written {
        Ok(()) => db.finish_run_creation(run).await.map_err(E::from),
        Err(e) => Err(e),
    };
    if let Err(e) = &ended {
        if let Err(failed) = scarab_engine::fail_run_creation(db, run, e.to_string(), now).await {
            // The run stays Pending and out of the work list: never scheduled,
            // but shown Pending until someone clears it.
            tracing::warn!(
                run = %run.0,
                creation_error = %e,
                error = %failed,
                "run creation failed and the run could not be marked Failed"
            );
        }
    }
    ended
}

/// Every write of [`persist_run_from_ir`] after the run row exists.
#[allow(clippy::too_many_arguments)] // a cohesive persist routine; splitting hides the flow
async fn write_run_from_ir(
    db: &dyn Db,
    run: &RunId,
    ir: &scarab_pipeline::PipelineIr,
    event: &scarab_forge::Event,
    pipeline: &str,
    read: PipelineRead<'_>,
    gov: &RunGovernance,
    excluded: &[String],
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    admitted: &AdmittedFacts<'_>,
    concurrency_group: Option<&str>,
    now: Timestamp,
) -> Result<(), TriggerError> {
    let locked_out = gov.locked_out();
    let no_params = std::collections::BTreeMap::new();
    let params_or_none = params.unwrap_or(&no_params);
    // Freeze the resolved launch parameters on the run so every step's
    // interpolation (`${{ inputs.… }}`) and `SCARAB_PARAM_*` env re-derive
    // deterministically (ADR-0043 §5).
    if let Some(params) = params {
        db.set_run_params(run, params).await?;
    }
    // Tenancy (ADR-0049): stamp the owning (org, project) from the trigger's
    // repo, so run reads/lists can be scoped by the caller's bindings.
    // Untenanted runs (no repo — inline dev submissions) stay global-only.
    if let Some(repo) = event.repo() {
        db.set_run_tenant(run, &repo.owner, &repo.name).await?;
        // The scheduler's project (`<org>/<repo>`): the Cache keys and saves
        // under it (ADR-0065), and the per-project in-flight cap counts by it
        // (ADR-0011). Nothing else writes it; without it a Run's Cache is off.
        db.set_run_scheduling(run, &format!("{}/{}", repo.owner, repo.name), 0)
            .await?;
        // Allocate the per-repo run number (ADR-0057 amendment) once the tenant
        // is known — the human `#N` handle. Untenanted inline runs skip this.
        db.allocate_run_number(run, &repo.owner, &repo.name).await?;
    }
    // Origin (the runs-list surface): stamp the trigger facts this run was born
    // from — trigger kind (always), Actor, symbolic ref, resolved commit, PR
    // number, and PR base and head branches — as discrete columns beside
    // tenancy. Sparse by nature (a cron run has no actor/ref/sha; only a PR has
    // a number, a base and a head);
    // carries no scheduling authority, purely for display/audit.
    db.set_run_origin(
        run,
        event.trigger_kind().as_str(),
        event.actor(),
        event.protection_ref().as_deref(),
        origin_sha(event).as_deref(),
        origin_pr_number(event),
        origin_pr_base(event).as_deref(),
        origin_pr_head(event).as_deref(),
    )
    .await?;
    // How the start arrived when a token made it (ADR-0086 §6): the
    // dispatch's DelegationTrail, beside the Actor.
    if let Some(via) = event.delegation_trail() {
        db.set_run_origin_via(run, &engine_delegation_trail(via))
            .await?;
    }
    // The pipeline name (the runs-list/detail "which pipeline is this") — the
    // explicit `name:` from the IR when set, else the bare `.scarab/<name>`
    // selection. Stamped beside origin.
    let pipeline_name = run_pipeline_name(ir, pipeline);
    db.set_run_pipeline(run, &pipeline_name).await?;
    // The Pipeline file as read, for the Run page's Manifest tab: the Run
    // shows the YAML it compiled even after the file changes or goes.
    db.set_run_pipeline_source(
        run,
        &scarab_engine::RunPipelineSource {
            path: pipeline.to_string(),
            source: read.yaml.to_string(),
            sha: read.sha.map(str::to_string),
        },
    )
    .await?;
    // The Headline (ADR-0057): the one human line saying what this run is about,
    // extracted from the trigger event (a push's commit subject; thread B/C fill
    // PR title / dispatch reason) — already subject-only + capped char-safe by
    // the extractor. Display/audit only, never in the CEL/interpolation context.
    // Only stamped when the trigger carried one (skipped otherwise, leaving NULL).
    if let Some(title) = event.trigger_title() {
        db.set_run_trigger_title(run, &title).await?;
    }
    db.store_run_ir(
        run,
        &serde_json::to_value(ir).unwrap_or(serde_json::Value::Null),
    )
    .await?;
    // The checked `event` values every launch renders (ADR-0076 §9), fixed
    // now so a rerun or retry renders the same ones.
    db.set_run_event_facts(run, admitted.event).await?;
    // The cache scope, fixed now for the same reason: a rerun reads and
    // writes the Cache its Run started with (git-bug efcec77).
    if let Some(scope) = &admitted.cache_scope {
        db.set_run_cache_scope(run, scope).await?;
    }
    // ADR-0037: record the deploy context (repo + environment + git ref) so
    // gate-approval-time admission can look up the environment's protection
    // rules directly, without parsing the stored IR blob. Deploy runs only.
    if let (RunGovernance::Governed { environment, .. }, Some(repo)) = (gov, event.repo()) {
        db.set_run_deploy_context(
            run,
            &scarab_engine::DeployContext {
                org: repo.owner.clone(),
                project: repo.name.clone(),
                environment: environment.clone(),
                // ADR-0037: persist the *symbolic* ref, because gate-approval-time
                // admission re-checks the Environment's allowed_refs and
                // approvers against this value and deployment history records it.
                // A SHA here would silently break the second allowed_refs check
                // (the gate would never release under a non-empty allowed_refs).
                // Refless deploy events fall back to the read ref.
                git_ref: event.protection_ref().unwrap_or_else(|| config_ref(event)),
                // A fork PR is locked out of this environment's secrets (ADR-0015)
                // and — by extension — its governed privilege grants (ADR-0039).
                locked_out,
            },
        )
        .await?;
    }
    // The deploy marker (ADR-0074 §2): a Run is a deploy Run when its pipeline
    // or any Step is marked `deploy: true` — read from the IR once, here. It
    // drives the Runs list filter and the Run page's deploy-Step mark, and
    // exempts the Run from newest-wins cancel (below).
    let is_deploy_run = ir.is_deploy();
    if is_deploy_run {
        let steps: Vec<StepId> = ir.deploy_steps().into_iter().map(StepId).collect();
        db.mark_deploy_run(run, &steps).await?;
    }
    // Newest-wins cancel applies only to a Run that is both ungoverned (no
    // Environment, ADR-0032) and not a deploy Run (ADR-0074 §2): neither an
    // in-flight Environment run nor an in-flight deploy is disposable.
    let cancellable = matches!(gov, RunGovernance::Ungoverned) && !is_deploy_run;
    // Concurrency group (ADR-0011, 0032): serialize this run against others in the
    // same group under its policy; the key was rendered before the Run was
    // created ([`concurrency_group_key`]).
    if let (Some(c), Some(group)) = (&ir.concurrency, concurrency_group) {
        // ADR-0032: a governed (environment-targeting) deploy still SERIALIZES
        // against its group, but must never silently cancel the current slot
        // holder — an in-flight production deploy is not disposable. So a governed
        // run always takes the queue-and-wait policy regardless of the pipeline's
        // declared `cancel-in-progress`; only ungoverned CI runs keep newest-wins
        // cancel. A deploy Run (ADR-0074 §2) queues the same way. (Mirrors the
        // supersede opt-out below.)
        let policy = if cancellable {
            ConcurrencyPolicy::from_wire(&c.policy)
        } else {
            ConcurrencyPolicy::Queue
        };
        db.set_run_concurrency(run, group, policy).await?;
    }
    // Newest-wins auto-cancel (ADR-0032): key non-deploy runs by (repo, ref,
    // pipeline) so a newer run supersedes older in-flight ones. A pipeline that
    // targets an Environment, or a deploy Run (ADR-0074 §2), opts out — a
    // superseded deploy must not be silently cancelled; no key means
    // `superseded_by` never returns it.
    if cancellable {
        if let Some(key) = supersede_key(event, pipeline) {
            db.set_supersede_key(run, &key).await?;
        }
    }
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::RunCreated,
        at: now,
    })
    .await?;
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        // The actor rides beside the trigger context, never in it (a login
        // is not matching or template data); a follow-up reads it back to
        // keep who started the chain (git-bug 149b4db).
        kind: EventPayload::Raw(match event.actor() {
            Some(actor) => serde_json::json!({ "trigger": event.context(), "actor": actor }),
            None => serde_json::json!({ "trigger": event.context() }),
        }),
        at: now,
    })
    .await?;
    for step in &ir.steps {
        let needs: Vec<StepId> = step.needs.0.iter().map(|n| StepId(n.clone())).collect();
        let step_id = StepId(step.id.clone());
        if let Some(kind) = &step.gate {
            // A gate step launches no unit — create it spec-less, then mark it a
            // durable suspend point of this kind (ADR-0008; engine: set_step_gate).
            // A `timer` gate carries its wait so the scheduler can auto-release.
            db.create_step_run(run, &step_id, None, &needs, now).await?;
            let timer = step.gate_after.map(|s| s as i64);
            db.set_step_gate(run, &step_id, kind, timer).await?;
            // A plugin gate names the installation that releases it
            // (ADR-0076 §7); nobody else can pass it.
            if let Some(g) = &step.plugin_gate {
                db.set_gate_releaser(run, &step_id, &g.releaser()).await?;
            }
        } else {
            // ADR-0039: admit the step's privilege request against the
            // Project's privilege grant in the target Environment (ADR-0071
            // §8), fail-closed. A rejected request aborts the
            // whole run creation with a diagnostic — never a silent downgrade.
            // Admitted against the image as Run creation knows it, rendered
            // by the launch's own renderer (ADR-0076): a stored template is
            // not an image, and a `${{` left in it pins no digest.
            let image = scarab_pipeline::preview_image(
                &step.image,
                step.scope.as_ref(),
                &step.matrix_values,
                params_or_none,
                admitted.event,
            );
            // A command the launch will refuse (a value from outside the
            // Pipeline that may not be in a command, ADR-0076) is reported
            // now, with the reason the Step will fail with. The Run is still
            // created: the refusal is the Step's, at launch, as for any value
            // that does not render.
            if let Err(reason) = scarab_pipeline::render(
                scarab_pipeline::Templates {
                    image: "",
                    command: &step.command,
                    env: &[],
                },
                step.scope.as_ref(),
                &step.matrix_values,
                scarab_pipeline::Facts::Preview {
                    params: params_or_none,
                    declared: &ir.interface.inputs,
                    event: admitted.event,
                },
            ) {
                tracing::warn!(step = %step.id, %reason, "step will fail when it launches");
            }
            let trusted_library = admitted.trusted_only.get(&step.id).cloned();
            // The sandbox (ADR-0018, amendment of 2026-11-12), as admission
            // decided it, with the library whose trust each launch checks
            // again. Admission refused the Run if a sandboxed Step had none.
            let sandbox = match (step.sandbox(), admitted.sandbox.get(&step.id)) {
                (Some(sandbox), Some(library)) => Some(scarab_engine::SandboxConfig {
                    sandbox,
                    org: event.repo().map(|r| r.owner.clone()).unwrap_or_default(),
                    library: library.clone(),
                }),
                (Some(_), None) => {
                    return Err(TriggerError::Pipeline(format!(
                        "step `{}`: its sandbox was not admitted",
                        step.id
                    )))
                }
                (None, _) => None,
            };
            // The registry credential: a fork pull request's Pipeline is read
            // at the PR head, so like a Run locked out of its Environment it
            // gets none at any launch.
            let registry_auth = step
                .registry_auth
                .then(|| scarab_engine::RegistryAuthConfig {
                    owner: event.repo().map(|r| r.owner.clone()).unwrap_or_default(),
                    name: event.repo().map(|r| r.name.clone()).unwrap_or_default(),
                    locked_out: locked_out || event.is_fork_code(),
                    library: admitted.registry.library.get(&step.id).cloned(),
                    forge_library: admitted.registry.forge.get(&step.id).cloned(),
                    registry_auth_json: None,
                    derived_auth: None,
                    // Decided at each launch, never at Run creation.
                    credential_eligible: false,
                });
            let (granted, k8s_overlay) = admit_step_privileges(
                step,
                gov,
                &image,
                admitted.author_overlay,
                admitted.placement,
            )
            .map_err(TriggerError::Pipeline)?;
            let spec = StepSpec {
                image: step.image.clone(),
                command: step.command.clone(),
                env: step.env.clone(),
                secrets: step.secrets.clone(),
                run_as_root: granted.run_as_root,
                run_as_user: step.security.as_ref().and_then(|s| s.non_root_uid()),
                add_capabilities: granted.add_capabilities,
                privileged: granted.privileged,
                timeout_seconds: step.timeout,
                workspace_inputs: vec![],
                // Per-PATH output publishing (ADR-0007): the backend prunes the
                // post-step snapshot to exactly these workspace-relative paths.
                // Empty = publish the whole workspace (the implicit default).
                workspace_outputs: step.outputs.clone().unwrap_or_default(),
                // Keyed directory Cache (ADR-0065 s1): the authored dirs/key
                // files persist with the spec; the scheduler resolves the key
                // and restore hints at launch.
                cache: cache_config(step),
                // The forge credential (ADR-0076 §9), as admission decided
                // it: a fork pull request (or a Run locked out of its
                // Environment's secrets) gets `read` whatever it asked for.
                // What each launch checks again is stored with it: that
                // lock to `read`, and the library the org trusted when the
                // Step may hold a long-lived token.
                forge_token: step.forge_token.and_then(|asked| {
                    let repo = event.repo()?;
                    let read_only = locked_out || event.is_fork_code();
                    Some(scarab_engine::ForgeTokenConfig {
                        access: if read_only {
                            scarab_pipeline::ForgeToken::Read
                        } else {
                            asked
                        },
                        owner: repo.owner.clone(),
                        name: repo.name.clone(),
                        read_only,
                        trusted_library: trusted_library.clone(),
                        credential: None,
                    })
                }),
                sandbox,
                registry_auth,
                build: None,
                artifacts: step.artifacts.clone(),
                // A compiled Step holds a list; a map left by a Step that
                // was not inlined refuses the Run, never runs it on no profile.
                placement_profiles: step
                    .placement_profiles
                    .compiled()
                    .map_err(|e| TriggerError::Pipeline(format!("step `{}`: {e}", step.id)))?
                    .to_vec(),
                resources: step.resources.clone(),
                k8s_overlay,
                oidc_token: None,
                resolved_secrets: Default::default(),
                // Sidecar services (ADR-0058) co-locate in this executed step's Pod.
                services: step.services.clone(),
                // Shared-service opt-in (ADR-0058): the executor labels this Pod
                // so each named service's NetworkPolicy admits it.
                uses: step.uses.clone(),
                // Matrix coordinate (ADR-0023): carried through so launch-time
                // interpolation resolves this leg's `${{ matrix.<dim> }}`.
                matrix_values: step.matrix_values.clone(),
                scope: step.scope.clone(),
            };
            db.create_step_run(run, &step_id, Some(&spec), &needs, now)
                .await?;
        }
        // A Step that holds a long-lived forge credential only because its
        // library is trusted consumes no workspace (ADR-0076 §9): no file
        // another Step wrote (a `.git/config`, a hook) is present while the
        // token is mounted.
        if admitted.trusted_only.contains_key(&step.id) {
            db.set_step_inputs(run, &step_id, &[]).await?;
        } else if let Some(inputs) = &step.inputs {
            // Explicit input workspaces (ADR-0007), when the step declares a
            // subset of its needs — sharpens restart skip-if-unchanged
            // (ADR-0027).
            let inputs: Vec<StepId> = inputs.iter().map(|i| StepId(i.clone())).collect();
            db.set_step_inputs(run, &step_id, &inputs).await?;
        }

        // A `when:`-excluded step is kept in the DAG (edges intact) but starts
        // Skipped, so the scheduler transitively skips its descendants (ADR-0033).
        // The transition and its journal entry are one commit (git-bug 586187a).
        if excluded.iter().any(|e| e == &step.id) {
            let transitioned = EventKind {
                version: EVENT_VERSION,
                run: run.clone(),
                kind: EventPayload::StepTransitioned {
                    step: step_id.clone(),
                    from: StepStatus::Pending,
                    to: StepStatus::Skipped,
                },
                at: now,
            };
            db.commit_step_transition(
                run,
                &step_id,
                StepStatus::Pending,
                StepStatus::Skipped,
                scarab_engine::AttemptFrontier::Any,
                None,
                std::slice::from_ref(&transitioned),
                &[],
            )
            .await?;
        }
    }
    Ok(())
}

/// Drain "run status changed" outbox notifications and post the matching commit
/// status back to the forge (ADR-0010, 0013). Exactly-once by the outbox: a
/// message is retired (`mark_dispatched`) only after a successful post; a post
/// that fails is left for redelivery (at-least-once, and `set_status` is
/// idempotent on the forge). Returns how many statuses were posted.
///
/// It posts the [`REFUSAL_STATUS`] messages the same way: the `failure` on a
/// commit whose pipeline the event did not start (it did not compile, or was
/// refused).
///
/// `public_url` is Scarab's public base URL: every status carries the
/// **required** deep-link back to its run (`{public_url}/<org>/<repo>/runs/{id}`,
/// ADR-0046) — a status without a way back to its run is a dead end. A
/// refusal has no Run; its link opens the repository page, or the org's
/// Environment settings for an Environment refusal.
pub async fn drain_forge_statuses(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    owner: &str,
    limit: u32,
    visibility_ms: i64,
    public_url: &str,
) -> Result<usize, DbError> {
    let mut msgs = db
        .claim_outbox(owner, Some(RUN_STATUS_CHANGED), limit, visibility_ms)
        .await?;
    msgs.extend(
        db.claim_outbox(owner, Some(REFUSAL_STATUS), limit, visibility_ms)
            .await?,
    );
    let mut posted = 0;
    for msg in msgs {
        let post = if msg.kind == REFUSAL_STATUS {
            refusal_status_post(&msg, public_url)
        } else {
            run_status_post(db, &msg, public_url).await?
        };
        // Nothing to post (no forge trigger, a superseded or malformed
        // message): retire it.
        let Some((repo, commit, status)) = post else {
            db.mark_dispatched(msg.id).await?;
            continue;
        };
        // Post the status. A failed post stays on the outbox for redelivery
        // (at-least-once; set_status is idempotent on the forge) but is no
        // longer SILENT: log it, count the failed delivery, and dead-letter the
        // MESSAGE after MAX_DELIVERY_ATTEMPTS so a permanently-rejected post —
        // e.g. HTTP 403 "Resource not accessible by integration" when the App
        // lacks statuses:write — surfaces instead of retrying forever. Mirrors
        // scheduler::reconcile poison handling (ADR-0047), but never dead-letters
        // the run: the run's verdict is independent of the forge accepting it.
        match forge.set_status(&repo, &commit, status).await {
            Ok(()) => {
                db.mark_dispatched(msg.id).await?;
                posted += 1;
            }
            Err(e) => {
                let failures = db.record_outbox_failure(msg.id).await?;
                crate::metrics::record_forge_status_failure();
                tracing::warn!(
                    run = %msg.run.0,
                    kind = %msg.kind,
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    sha = %commit.sha,
                    failures,
                    error = %e,
                    "forge set_status failed; left on outbox for redelivery"
                );
                if failures >= MAX_DELIVERY_ATTEMPTS {
                    db.dead_letter_outbox(msg.id).await?;
                    crate::metrics::record_forge_status_dead_lettered();
                    tracing::error!(
                        run = %msg.run.0,
                        kind = %msg.kind,
                        repo = %format!("{}/{}", repo.owner, repo.name),
                        sha = %commit.sha,
                        failures,
                        error = %e,
                        "forge set_status dead-lettered as poison — status will NOT be \
                         posted; check the forge App's statuses:write permission"
                    );
                }
            }
        }
    }
    Ok(posted)
}

/// The status a [`RUN_STATUS_CHANGED`] message posts, or `None` when it
/// posts nothing: a Run with no forge trigger (API, manual), a malformed
/// payload, or a post a newer verdict superseded.
async fn run_status_post(
    db: &dyn Db,
    msg: &scarab_engine::OutboxMessage,
    public_url: &str,
) -> Result<
    Option<(
        scarab_forge::RepoRef,
        scarab_forge::Commit,
        scarab_forge::Status,
    )>,
    DbError,
> {
    let Some((repo, sha)) = run_forge_coords(db, &msg.run).await? else {
        return Ok(None);
    };
    let to = msg
        .payload
        .get("to")
        .and_then(|v| serde_json::from_value::<RunStatus>(v.clone()).ok());
    let Some(to) = to else {
        return Ok(None); // malformed payload → drop, don't loop
    };
    // A superseded post is retired unposted (red team R2-E5): delivery
    // is at-least-once, so a post that failed and is redelivered after
    // its lease can land AFTER a newer verdict and leave the forge on the
    // old one — a green rerun's required check stuck red. A post with no
    // generation (written before it was carried) cannot be ordered, and
    // is posted as before.
    if let Some(generation) = msg.payload.get("generation").and_then(|g| g.as_u64()) {
        if status_post_superseded(db, &msg.run, generation, to).await? {
            return Ok(None);
        }
    }
    let status = scarab_forge::Status {
        context: status_context(db.run_pipeline(&msg.run).await?.as_deref()),
        state: run_status_to_forge(to),
        target_url: run_page_url(public_url, &repo, &msg.run),
        description: None,
    };
    let commit = scarab_forge::Commit {
        sha,
        message: String::new(),
    };
    Ok(Some((repo, commit, status)))
}

/// The web UI's page for `run` of `repo`: `/<org>/<repo>/runs/<id>`. The UI
/// has no `/runs/<id>` route: that path matched its `/:org/:repo` route and
/// opened an empty repository view for an org named `runs`. A Run triggered
/// from a forge belongs to the Scarab org named for the repository's owner,
/// so the owner and name are the page's org and repo.
fn run_page_url(public_url: &str, repo: &scarab_forge::RepoRef, run: &RunId) -> String {
    format!(
        "{}/{}/{}/runs/{}",
        public_url.trim_end_matches('/'),
        scarab_pipeline::url_path_segment(&repo.owner),
        scarab_pipeline::url_path_segment(&repo.name),
        scarab_pipeline::url_path_segment(&run.0)
    )
}

/// The `failure` status a [`REFUSAL_STATUS`] message posts
/// ([`enqueue_refusal_status`]), or `None` for a malformed payload.
fn refusal_status_post(
    msg: &scarab_engine::OutboxMessage,
    public_url: &str,
) -> Option<(
    scarab_forge::RepoRef,
    scarab_forge::Commit,
    scarab_forge::Status,
)> {
    let p = &msg.payload;
    let field = |v: &serde_json::Value| v.as_str().map(str::to_string);
    let repo = scarab_forge::RepoRef {
        owner: field(&p["repo"]["owner"])?,
        name: field(&p["repo"]["name"])?,
    };
    let commit = scarab_forge::Commit {
        sha: field(&p["sha"])?,
        message: String::new(),
    };
    let status = scarab_forge::Status {
        context: field(&p["context"])?,
        state: scarab_forge::StatusState::Failure,
        target_url: format!(
            "{}{}",
            public_url.trim_end_matches('/'),
            field(&p["target_path"])?
        ),
        description: field(&p["description"]),
    };
    Some((repo, commit, status))
}

/// Whether a `to` post of `run` from reopen generation `generation` is
/// superseded by a newer verdict the forge already has (red team R2-E5):
///
/// - it is from an older generation than the run's current one — the run
///   was reopened since, and the newer generation's posts own the forge; or
/// - it is a non-terminal post of the current generation and the run has
///   settled in it: a run goes non-terminal → terminal once per generation,
///   so the terminal post is the newer word. This holds whatever state the
///   terminal post's delivery is in. Asking whether the terminal post is
///   still pending is check-then-act across replicas: replica A can have
///   the forge accept the terminal post and not yet mark it dispatched
///   while replica B sees it pending and posts `pending` after it (red team
///   F9), leaving a settled Run's check pending for good; or
/// - a redelivery replaced the run (ADR-0083 §4): a `failure` post still on
///   the outbox would otherwise land after its replacement's `success`.
async fn status_post_superseded(
    db: &dyn Db,
    run: &RunId,
    generation: u64,
    to: RunStatus,
) -> Result<bool, DbError> {
    // A Run a redelivery replaced (ADR-0083 §4): its posts are older than
    // every post of its replacement, which was created after it.
    if db
        .run_creation_state(run)
        .await?
        .is_some_and(|s| s.replaced_by.is_some())
    {
        return Ok(true);
    }
    let current = db.run_reopen_generation(run).await?;
    if generation < current {
        return Ok(true);
    }
    if to.is_terminal() || generation != current {
        return Ok(false);
    }
    Ok(db
        .run_status(run)
        .await?
        .is_some_and(|settled| settled.is_terminal()))
}

/// The commit-status context a Run posts under: `scarab/<pipeline>`, one per
/// pipeline, so two pipelines on one commit do not overwrite each other's
/// status. `<pipeline>` is the Run's pipeline name (its `name:`, else the
/// file name). A Run with no stamped name posts under `scarab`.
fn status_context(pipeline: Option<&str>) -> String {
    match pipeline.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => format!("scarab/{p}"),
        None => "scarab".into(),
    }
}

/// Map a run's lifecycle status to a forge commit-status state (ADR-0010).
fn run_status_to_forge(s: RunStatus) -> scarab_forge::StatusState {
    use scarab_forge::StatusState;
    match s {
        RunStatus::Pending | RunStatus::Running | RunStatus::Suspended => StatusState::Pending,
        RunStatus::Succeeded => StatusState::Success,
        RunStatus::Failed | RunStatus::DeadLettered => StatusState::Failure,
        RunStatus::Cancelled => StatusState::Error,
    }
}

/// The trigger context (`event`) a Run was created from, and its actor, as
/// [`persist_run_from_ir`] recorded them on the Run's event log. Reads only
/// that record ([`Db::run_trigger_record`]), not the whole log: a launch
/// reads it for every Step.
pub(crate) async fn run_trigger(
    db: &dyn Db,
    run: &RunId,
) -> Result<Option<(serde_json::Value, Option<String>)>, DbError> {
    Ok(db.run_trigger_record(run).await?.and_then(|v| {
        let event = &v["trigger"]["event"];
        event
            .is_object()
            .then(|| (event.clone(), v["actor"].as_str().map(str::to_string)))
    }))
}

/// The trigger a recorded trigger's chain starts from: the trigger itself,
/// or for a follow-up (`upstream`, which builds its upstream Run's commit)
/// the trigger of the Run that started the chain, at most 16 links away.
/// `None` when a link names no upstream Run, an upstream Run recorded no
/// trigger, or the chain is longer (a cycle). Each link is one
/// [`run_trigger`] read.
pub(crate) async fn trigger_chain_root(
    db: &dyn Db,
    trigger: &serde_json::Value,
) -> Result<Option<serde_json::Value>, DbError> {
    let mut trigger = trigger.clone();
    // A chain is a few Runs long; the bound stops a corrupt cycle.
    for _ in 0..16 {
        if trigger["kind"].as_str() != Some("upstream") {
            return Ok(Some(trigger));
        }
        let Some(upstream) = trigger["run"].as_str().filter(|r| !r.is_empty()) else {
            return Ok(None);
        };
        match run_trigger(db, &RunId(upstream.to_string())).await? {
            Some((upstream, _actor)) => trigger = upstream,
            None => return Ok(None),
        }
    }
    Ok(None)
}

/// Whether the trigger a chain starts from ([`trigger_chain_root`]) is fork
/// code (ADR-0086 §9): a pull request, manual or api trigger unless its
/// recorded `fork` is exactly `false`; never a push, tag, release, cron or
/// comment trigger; any other kind always.
pub(crate) fn root_trigger_is_fork_code(root: &serde_json::Value) -> bool {
    match root["kind"].as_str() {
        Some("push" | "tag" | "release" | "cron" | "comment") => false,
        Some("pull_request" | "manual" | "api") => root["fork"].as_bool() != Some(false),
        _ => true,
    }
}

/// Whether a Run's recorded trigger (its [`run_trigger`] event) says it
/// builds fork code (ADR-0086 §9), failing closed:
/// - a pull request, manual or api trigger is fork code unless its recorded
///   `fork` is exactly `false`; a dispatch recorded before the flag was
///   stored has none, so it counts as fork code;
/// - a follow-up (`upstream`) builds its upstream Run's commit, so the chain
///   is followed to the Run that started it, at most 16 links; a link with no
///   upstream Run id, an upstream Run with no recorded trigger, or a longer
///   chain (a cycle) is fork code;
/// - a push, tag, release, cron or comment trigger is not;
/// - any other kind is fork code.
///
/// The step OIDC token reads the same chain but also refuses a comment
/// trigger (`secret_executor::builds_repository_code`).
pub async fn trigger_is_fork_code(
    db: &dyn Db,
    trigger: &serde_json::Value,
) -> Result<bool, DbError> {
    Ok(match trigger_chain_root(db, trigger).await? {
        Some(root) => root_trigger_is_fork_code(&root),
        None => true,
    })
}

/// Recover a run's `(repo, sha)` from the normalized trigger recorded on its
/// event log (persisted by [`persist_run_from_ir`]).
async fn run_forge_coords(
    db: &dyn Db,
    run: &RunId,
) -> Result<Option<(scarab_forge::RepoRef, String)>, DbError> {
    for e in db.events(run).await? {
        if let EventPayload::Raw(v) = &e.kind {
            let ev = &v["trigger"]["event"];
            if let (Some(owner), Some(name), Some(sha)) = (
                ev["repo"]["owner"].as_str(),
                ev["repo"]["name"].as_str(),
                ev["sha"].as_str(),
            ) {
                return Ok(Some((
                    scarab_forge::RepoRef {
                        owner: owner.to_string(),
                        name: name.to_string(),
                    },
                    sha.to_string(),
                )));
            }
        }
    }
    Ok(None)
}

/// A verified delivery must carry its id when a registry is wired: without
/// one it could not be deduplicated. GitHub sends `X-GitHub-Delivery` and
/// Forgejo `X-Forgejo-Delivery` / `X-Gitea-Delivery` on every delivery, so
/// only a hand-made request lacks it. With no registry (dev) nothing is
/// deduplicated and no id is needed.
fn require_delivery_id(st: &AppState, delivery_id: &str) -> Result<(), ApiError> {
    if st.connections.is_some() && delivery_id.is_empty() {
        return Err(ApiError::BadRequest("missing delivery id".into()));
    }
    Ok(())
}

/// A turn for one delivery ([`DeliverySlots`]), taken before its id is
/// recorded. Waits at most [`WEBHOOK_DELIVERY_SLOT_WAIT`], then answers 503
/// with nothing recorded, so the forge's redelivery is processed. A sender
/// that goes away while this waits has recorded nothing either.
async fn delivery_slot(st: &AppState) -> Result<tokio::sync::OwnedSemaphorePermit, ApiError> {
    let slots = &st.delivery_slots;
    match tokio::time::timeout(slots.wait, slots.permits.clone().acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) | Err(_) => Err(ApiError::Unavailable(
            "too many webhook deliveries are running; redeliver later".into(),
        )),
    }
}

/// The answer to a delivery whose id was already recorded.
fn duplicate_delivery() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::OK,
        Json(serde_json::json!({ "ignored": "duplicate delivery" })),
    )
}

/// A try that read nothing because the forge could not be read: the
/// delivery stays unfinished, so the forge's redelivery is processed, and
/// the answer is 502.
fn refuse_unread_delivery(
    forge: scarab_forge::ForgeKind,
    delivery_id: &str,
    why: &str,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    tracing::warn!(
        forge = forge.as_str(),
        delivery = %delivery_id,
        reason = %why,
        "webhook delivery decided nothing: the forge could not be read"
    );
    Err(ApiError::BadGateway(
        "the forge could not be read; redeliver".into(),
    ))
}

/// One try of a webhook delivery (ADR-0083 §7), as the store began it.
pub(crate) struct DeliveryTryState {
    forge: scarab_forge::ForgeKind,
    id: String,
    /// This try inserted the delivery row.
    first: bool,
    /// When the delivery arrived (unix ms, the store's clock).
    at: i64,
    /// What an earlier try pinned.
    pins: Option<scarab_forge::DeliveryPins>,
    /// This try's lease token: only it ends the try.
    token: String,
}

/// How a try of a webhook delivery starts.
enum TryStart {
    /// Process it; `None` with no registry wired (dev), where nothing is
    /// deduplicated.
    Run(Option<DeliveryTryState>),
    /// The delivery is finished: a replay.
    Duplicate,
}

/// The replay guard and try lease (ADR-0046, ADR-0083 §7): begin a try of
/// `delivery_id`. A finished delivery is a duplicate; one another try holds
/// is answered 409 on any replica, before any forge read. With no registry
/// wired (dev) nothing is deduplicated. With one wired, an empty id was
/// refused before this ([`require_delivery_id`]).
async fn start_delivery_try(
    st: &AppState,
    forge: scarab_forge::ForgeKind,
    delivery_id: &str,
) -> Result<TryStart, ApiError> {
    let (Some(connections), false) = (st.connections.as_ref(), delivery_id.is_empty()) else {
        return Ok(TryStart::Run(None));
    };
    let begun = connections
        .begin_delivery_try(
            forge,
            delivery_id,
            scarab_engine::UNFINISHED_CREATION_BOUND_MS,
        )
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
    let (first, at, pins, token) = match begun {
        scarab_forge::DeliveryTry::Finished => return Ok(TryStart::Duplicate),
        scarab_forge::DeliveryTry::Held => return Err(delivery_held()),
        scarab_forge::DeliveryTry::First { at, token } => (true, at, None, token),
        scarab_forge::DeliveryTry::Again { at, pins, token } => (false, at, pins, token),
    };
    Ok(TryStart::Run(Some(DeliveryTryState {
        forge,
        id: delivery_id.to_string(),
        first,
        at,
        pins,
        token,
    })))
}

/// The answer to a delivery another try is processing (ADR-0083 §7).
fn delivery_held() -> ApiError {
    ApiError::Conflict("this delivery is being processed by another try; redeliver later".into())
}

/// End a try begun with [`start_delivery_try`]: clear its lease, and mark
/// the delivery finished when every Pipeline is decided. A failure is
/// logged: the lease then lapses on its own, and the delivery stays as it
/// was.
async fn end_delivery_try(st: &AppState, try_: Option<&DeliveryTryState>, finished: bool) {
    let (Some(t), Some(connections)) = (try_, st.connections.as_ref()) else {
        return;
    };
    if let Err(e) = connections
        .end_delivery_try(t.forge, &t.id, &t.token, finished)
        .await
    {
        tracing::warn!(
            forge = t.forge.as_str(),
            delivery = %t.id,
            error = %e,
            "ending a webhook delivery's try failed; its lease lapses on its own"
        );
    }
}

/// What a delivery is pinned to on its first try (ADR-0083 §1, §5): the
/// commit `.scarab/` is read at — the event's commit, or for a comment `HEAD`
/// and for a tag or release the tag, resolved once — and, for a push, a pull
/// request or a comment on a pull request, the ref or pull request and its
/// commit then.
///
/// `None` when a comment's, tag's or release's commit cannot be resolved:
/// this try reads `.scarab/` at the symbolic ref, as 0.7.1 did, nothing is
/// pinned, and the next try resolves again. A pull request whose head cannot
/// be read is pinned with no head: the comment then runs on a later try as a
/// comment not on a pull request does. A comment on a pull request that a
/// later try (`first` false) pins gets no head either: the pull request's
/// head then is not the one the comment arrived at.
async fn resolve_delivery_pins(
    forge: &dyn scarab_forge::ForgePort,
    event: &scarab_forge::Event,
    first: bool,
) -> Option<scarab_forge::DeliveryPins> {
    use scarab_forge::Event;
    let repo = event.repo()?;
    let scope_key = |scope: scarab_engine::HeadScope| Some(scope.key(&repo.owner, &repo.name));
    let resolve = |r: String| async move {
        match forge_read_retried(|| forge.latest_commit(repo, &r)).await {
            Ok(c) => Some(c.sha),
            Err(e) => {
                tracing::warn!(
                    git_ref = %r,
                    error = %e,
                    "the delivery's commit could not be resolved; reading .scarab/ at the ref"
                );
                None
            }
        }
    };
    let unpinned = |config_sha: String| scarab_forge::DeliveryPins {
        config_sha,
        head_scope: None,
        head_sha: None,
    };
    Some(match event {
        Event::Push { r#ref, after, .. } => scarab_forge::DeliveryPins {
            config_sha: after.clone(),
            head_scope: scope_key(scarab_engine::HeadScope::Ref(r#ref.clone())),
            head_sha: Some(after.clone()),
        },
        Event::PullRequest { number, head, .. } => scarab_forge::DeliveryPins {
            config_sha: head.clone(),
            head_scope: scope_key(scarab_engine::HeadScope::PullRequest(*number as i64)),
            head_sha: Some(head.clone()),
        },
        Event::Comment {
            issue,
            pull_request,
            ..
        } => {
            let config_sha = resolve(config_ref(event)).await?;
            if !*pull_request || !first {
                return Some(unpinned(config_sha));
            }
            match forge_read_retried(|| forge.pull_request_head(repo, *issue)).await {
                Ok(head) => scarab_forge::DeliveryPins {
                    config_sha,
                    head_scope: scope_key(scarab_engine::HeadScope::PullRequest(*issue as i64)),
                    head_sha: Some(head),
                },
                Err(e) => {
                    tracing::warn!(
                        pull_request = issue,
                        error = %e,
                        "the pull request's head could not be read; the comment is pinned \
                         with no head"
                    );
                    unpinned(config_sha)
                }
            }
        }
        Event::Tag { .. } | Event::Release { .. } => unpinned(resolve(config_ref(event)).await?),
        _ => unpinned(config_ref(event)),
    })
}

/// The head a later try of a delivery checks (ADR-0083 §5), from what its
/// first try pinned: a push's ref, a pull request, or the pull request a
/// comment is on. `None` for a tag, a release and a comment not on a pull
/// request, which always run.
fn delivery_head(
    event: &scarab_forge::Event,
    pins: &scarab_forge::DeliveryPins,
) -> Option<DeliveryHead> {
    use scarab_forge::Event;
    let sha = pins.head_sha.clone()?;
    pins.head_scope.as_ref()?;
    match event {
        Event::Push { r#ref, .. } => Some(DeliveryHead {
            scope: scarab_engine::HeadScope::Ref(r#ref.clone()),
            sha,
            name: format!("`{ref}`", ref = r#ref),
        }),
        Event::PullRequest { number, .. } => Some(DeliveryHead {
            scope: scarab_engine::HeadScope::PullRequest(*number as i64),
            sha,
            name: format!("pull request #{number}"),
        }),
        Event::Comment {
            issue,
            pull_request: true,
            ..
        } => Some(DeliveryHead {
            scope: scarab_engine::HeadScope::PullRequest(*issue as i64),
            sha,
            name: format!("pull request #{issue}"),
        }),
        _ => None,
    }
}

/// The shared tail of every webhook ingest: read in-repo `.scarab` config at
/// the commit the delivery is pinned to, compile, and start Runs if a
/// pipeline's `on:` matches (ADR-0010). Without a forge wired we can only
/// acknowledge the delivery.
///
/// With a try (`try_`), what each Pipeline file decided is recorded once
/// per delivery (ADR-0083), and the second value says whether every
/// Pipeline is decided, so the delivery is finished:
///
/// * the forge could not be read and nothing was decided: 502;
/// * some decided and a file left undecided (unreadable, a store or
///   admission error): 502, the body naming what ran, what did not and
///   what is undecided;
/// * a Pipeline whose Run another try is still creating: 409;
/// * every Pipeline decided by earlier tries: 200 `duplicate delivery`.
async fn ingest_event(
    st: &AppState,
    event: scarab_forge::Event,
    kind: scarab_forge::ForgeKind,
    try_: Option<&DeliveryTryState>,
) -> (
    Result<(StatusCode, Json<serde_json::Value>), ApiError>,
    bool,
) {
    let delivery_id = try_.map_or("", |t| t.id.as_str());
    let Some(forge) = st.forge.as_ref() else {
        return (
            Ok((
                StatusCode::OK,
                Json(serde_json::json!({ "ignored": "no forge configured" })),
            )),
            true,
        );
    };
    // A repo the forge covers but no admin has enabled has no Project, and a
    // bound one the connection no longer reaches cannot be read: their events
    // are acknowledged and dropped, before any forge read. A 2xx, so
    // the forge does not retry a delivery that will never be acted on (a
    // GitHub App delivers every covered repo's events, enabled or not).
    let mut connection_id = None;
    if let (Some(connections), Some(repo)) = (st.connections.as_ref(), event.repo()) {
        let bound = match connections.resolve(repo).await {
            Ok(bound) => bound,
            Err(e) => return (Err(ApiError::Db(DbError::Other(e.to_string()))), false),
        };
        match bound {
            None => {
                return (
                    Ok((
                        StatusCode::OK,
                        Json(serde_json::json!({ "ignored": "repository not enabled" })),
                    )),
                    true,
                )
            }
            // The connection no longer reaches it (the App's installation
            // stopped covering it): no forge read could succeed.
            Some(r) if r.unreachable_since.is_some() => {
                return (
                    Ok((
                        StatusCode::OK,
                        Json(serde_json::json!({ "ignored": "repository unreachable" })),
                    )),
                    true,
                )
            }
            Some(r) => connection_id = Some(r.connection.id),
        }
    }
    let no_match = || {
        Ok((
            StatusCode::OK,
            Json(serde_json::json!({ "ignored": "no matching pipeline" })),
        ))
    };
    if matches!(event, scarab_forge::Event::Cron { .. }) {
        return (no_match(), true);
    }
    // ADR-0083 §1: every try reads `.scarab/` at the commit the first try
    // resolved, and a later try checks the head the first try saw (§5).
    let mut delivery = None;
    if let (Some(t), Some(connection_id), Some(connections)) =
        (try_, connection_id, st.connections.as_ref())
    {
        let pins = match &t.pins {
            Some(pins) => Some(pins.clone()),
            None => match resolve_delivery_pins(forge.as_ref(), &event, t.first).await {
                Some(resolved) => match connections.pin_delivery(t.forge, &t.id, &resolved).await {
                    Ok(pins) => Some(pins),
                    Err(e) => return (Err(ApiError::Db(DbError::Other(e.to_string()))), false),
                },
                // Not pinned: this try reads at the symbolic ref.
                None => None,
            },
        };
        delivery = Some(DeliveryRun {
            connection_id,
            delivery_id: t.id.clone(),
            forge: t.forge,
            first: t.first,
            at: Timestamp(t.at),
            head: pins.as_ref().and_then(|p| delivery_head(&event, p)),
            read_sha: pins.as_ref().map(|p| p.config_sha.clone()),
            read_ref: pins.map_or_else(|| config_ref(&event), |p| p.config_sha),
            unread: Vec::new(),
        });
    }
    let read_ref = delivery
        .as_ref()
        .map_or_else(|| config_ref(&event), |d| d.read_ref.clone());
    let read = match read_event_pipelines(forge.as_ref(), &event, &read_ref).await {
        Ok(read) => read,
        Err(TriggerError::Forge(e)) => {
            return (
                refuse_unread_delivery(kind, delivery_id, &e.to_string()),
                false,
            )
        }
        Err(TriggerError::Db(e)) => return (Err(ApiError::Db(e)), false),
        // A file that is not UTF-8 stays so on every try.
        Err(e) => return (Err(ApiError::BadRequest(e.to_string())), true),
    };
    let complete = read.complete;
    let files = read.files;
    if let Some(d) = delivery.as_mut() {
        d.unread = read.unread;
    }
    // On the webhook path a file that could not be read is listed as
    // undecided; only a listing that failed leaves the answer without one.
    let answer_complete = match &delivery {
        Some(_) => read.listed,
        None => complete,
    };
    // A push to the live default branch rewrites the cron schedule index
    // (git-bug 5d5fc8a) from the files this delivery read anyway, when
    // every read succeeded.
    if let (Some(store), true) = (st.schedules.as_ref(), complete) {
        schedules::index_push(
            forge.as_ref(),
            store.as_ref(),
            st.clock.as_ref(),
            &event,
            &files,
        )
        .await;
    }
    let triggered = trigger_runs_from_files(
        forge.as_ref(),
        st.db.as_ref(),
        st.clock.as_ref(),
        st.admission_ports(),
        &event,
        &files,
        complete,
        delivery.as_ref(),
    )
    .await;
    let outcome = match triggered {
        Ok(outcome) => outcome,
        // Without a try (dev): an `invoke:` library the forge could not
        // read, before anything was recorded.
        Err(TriggerError::Forge(e)) => {
            return (
                refuse_unread_delivery(kind, delivery_id, &e.to_string()),
                false,
            )
        }
        Err(TriggerError::Db(e)) => return (Err(ApiError::Db(e)), false),
        Err(e @ TriggerError::Pipeline(_)) if !complete => {
            return (
                Err(ApiError::BadRequest(format!(
                    "{e}; another Pipeline file could not be read from the forge"
                ))),
                false,
            )
        }
        Err(e) => return (Err(ApiError::BadRequest(e.to_string())), true),
    };
    delivery_answer(&event, kind, delivery_id, answer_complete, outcome)
}

/// The answer to a webhook delivery from what its try decided
/// ([`ingest_event`]), and whether the delivery is finished.
fn delivery_answer(
    event: &scarab_forge::Event,
    kind: scarab_forge::ForgeKind,
    delivery_id: &str,
    complete: bool,
    outcome: TriggerOutcome,
) -> (
    Result<(StatusCode, Json<serde_json::Value>), ApiError>,
    bool,
) {
    let undecided = !outcome.undecided.is_empty() || !complete;
    let run_ids: Vec<&str> = outcome.runs.iter().map(|r| r.0.as_str()).collect();
    let mut body = serde_json::json!({
        "run_ids": run_ids,
        "trigger": event.trigger_kind(),
    });
    if !outcome.refused.is_empty() {
        body["refused"] = serde_json::json!(outcome.refused);
    }
    if !outcome.earlier.is_empty() {
        body["earlier"] = serde_json::json!(outcome.earlier);
    }
    // A Run another try is still creating (ADR-0083 §4): the other
    // Pipelines are decided; this one waits for that try or for the bound.
    if outcome.busy {
        tracing::warn!(
            forge = kind.as_str(),
            delivery = %delivery_id,
            "webhook delivery left a Pipeline to another try that is still creating its Run"
        );
        return (Err(delivery_held()), false);
    }
    if undecided {
        tracing::warn!(
            forge = kind.as_str(),
            delivery = %delivery_id,
            undecided = ?outcome.undecided,
            "webhook delivery left Pipelines undecided; a redelivery decides them"
        );
        let nothing = outcome.runs.is_empty()
            && outcome.refused.is_empty()
            && outcome.earlier.is_empty()
            && outcome.compile_error.is_none();
        if nothing && outcome.undecided.is_empty() {
            return (
                refuse_unread_delivery(kind, delivery_id, "a Pipeline file could not be read"),
                false,
            );
        }
        body["undecided"] = serde_json::json!(outcome.undecided);
        body["incomplete"] = serde_json::json!(true);
        body["error"] = serde_json::json!(match &outcome.compile_error {
            Some(text) =>
                format!("pipeline: {text}; another Pipeline file could not be decided; redeliver"),
            None => "a Pipeline file could not be decided; redeliver".to_string(),
        });
        return (Ok((StatusCode::BAD_GATEWAY, Json(body))), false);
    }
    // ADR-0009: a file that does not compile stopped the delivery.
    if let Some(text) = outcome.compile_error {
        return (Err(ApiError::BadRequest(format!("pipeline: {text}"))), true);
    }
    // ADR-0071 §2: every deploy pipeline the Environment refused is named
    // in the body as `refused: [{pipeline, environment, reason}]` — beside
    // the runs that did start, or alone (200: nothing was accepted, but
    // "no matching pipeline" would misdescribe a pipeline that matched
    // and was refused).
    if !outcome.runs.is_empty() {
        return (Ok((StatusCode::ACCEPTED, Json(body))), true);
    }
    if !outcome.refused.is_empty() {
        body.as_object_mut().map(|b| b.remove("run_ids"));
        return (Ok((StatusCode::OK, Json(body))), true);
    }
    // Every Pipeline decided by earlier tries (ADR-0083 §7).
    if outcome.not_run.is_empty() && !outcome.earlier.is_empty() {
        return (Ok(duplicate_delivery()), true);
    }
    let mut body = serde_json::json!({ "ignored": "no matching pipeline" });
    if !outcome.earlier.is_empty() {
        body["earlier"] = serde_json::json!(outcome.earlier);
    }
    (Ok((StatusCode::OK, Json(body))), true)
}

/// The API base every GitHub App installation connection talks to.
pub(crate) const GITHUB_API_BASE: &str = "https://api.github.com";

/// Apply an installation delivery to the registry: installing the App
/// registers its connection, serving the Org of the installation's account
/// (git-bug 19b0a45).
///
/// Enabling a repository is opt-in. The delivery binds none of the repos it
/// adds: they are available, listed on the org's repositories page, and an
/// admin enables the ones Scarab should build (`POST
/// /v1/connections/{id}/repos`). So a repo an admin disabled stays disabled
/// whatever the forge sends next.
///
/// Nothing is unbound either. A bound repo the installation stops covering,
/// or every bound repo when the App is uninstalled or suspended, is marked
/// unreachable and keeps its Project (Environments, secrets, grants); its
/// events are ignored and no forge call is made for it. The mark clears when
/// a delivery covers the repo again (or a re-sync lists it). Only an admin's
/// unbind removes the Project.
///
/// The connection `github-install-<id>` records its installation id, the
/// account's login (display only, refreshed on every delivery) and the
/// account's immutable id, so once it serves an Org its tokens are minted
/// from that installation only. A connection that already serves an Org
/// keeps it. An unassigned one takes the account's Org only when
/// [`delivery_assign_refusal`] finds nothing against it: every repo already
/// bound through it is the account's, and the Org is new or is already
/// served by a GitHub connection of the same account id. Otherwise it is
/// registered (or stays) **unassigned**, binds none of the delivery's
/// repos, and waits for a global admin to assign it
/// (`PUT /v1/connections/{id}/org`).
async fn register_installation(
    st: &AppState,
    connections: &dyn scarab_forge::ForgeConnectionStore,
    sync: &scarab_forge_github::InstallationSync,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let registry = |e: scarab_forge::RegistryError| ApiError::Db(DbError::Other(e.to_string()));
    let account = sync.account.trim();
    if account.is_empty() {
        return Err(ApiError::BadRequest(
            "installation delivery carries no account login, so it has no org".into(),
        ));
    }
    let conn_id = format!("github-install-{}", sync.installation_id);
    let existing = connections
        .get_connection(&conn_id)
        .await
        .map_err(registry)?;
    let mut org = match &existing {
        Some(conn) => {
            connections
                .set_connection_account(&conn_id, sync.account_id, account)
                .await
                .map_err(registry)?;
            conn.org.clone()
        }
        None => {
            connections
                .put_connection(&scarab_forge::ForgeConnection {
                    id: conn_id.clone(),
                    kind: scarab_forge::ForgeKind::GitHub,
                    base_url: GITHUB_API_BASE.into(),
                    // The App credential is shared across installations; the
                    // composition root registers it under this handle.
                    credential_ref: GITHUB_APP_CREDENTIAL_REF.into(),
                    org: None,
                    installation_id: Some(sync.installation_id),
                    account_id: sync.account_id,
                    account_login: Some(account.to_string()),
                })
                .await
                .map_err(registry)?;
            None
        }
    };
    if org.is_none() {
        let account_id = sync.account_id;
        let outcome = match org_name_problem(account) {
            Some(problem) => Err(problem),
            None => connections
                .assign_connection_org(&conn_id, account, &|view| {
                    delivery_assign_refusal(view, account, account_id)
                })
                .await
                .map_err(registry)?,
        };
        match outcome {
            Ok(assigned) => org = assigned.org,
            Err(reason) => tracing::warn!(
                connection = %conn_id,
                account = %account,
                reason = %reason,
                "GitHub installation left unassigned; a global admin assigns it"
            ),
        }
    }
    // Nothing is bound or unbound here. The added repos that are not bound
    // are available and wait for an admin to enable them; bound repos the
    // installation stops (or starts again) covering are marked unreachable
    // (or reachable again).
    let now = st.clock.now().await.0;
    let reach = scarab_forge_github::apply_installation_reach(connections, &conn_id, sync, now)
        .await
        .map_err(registry)?;
    Ok((
        StatusCode::OK,
        Json(serde_json::json!({
            "registered": {
                "available": sync.added.len(),
                "unreachable": reach.marked,
                "reachable_again": reach.cleared,
                "org": org,
            },
        })),
    ))
}

/// Two connections reach the same forge: the same kind and API base URL.
fn same_forge(a: &scarab_forge::ForgeConnection, b: &scarab_forge::ForgeConnection) -> bool {
    a.kind == b.kind && a.base_url.trim_end_matches('/') == b.base_url.trim_end_matches('/')
}

/// The part of every Org assignment rule that is about the connection
/// itself and the Org's other connections (git-bug 19b0a45):
///
/// * every repo already bound through it is owned by `org` and homed there:
///   assigning a connection that holds another owner's Project would hand
///   that Project to `org`'s admins;
/// * no connection serving `org` reaches another forge or host: an account
///   of the same name there is not known to be the same account.
fn assign_base_refusal(view: &scarab_forge::OrgAssignView, org: &str) -> Option<String> {
    let conn = &view.conn;
    if let Some((repo, _)) = view
        .bindings
        .iter()
        .find(|(repo, homed)| repo.owner != org || homed != org)
    {
        return Some(format!(
            "`{}/{}` is bound through connection `{}` and is not `{org}`'s; unbind it or \
             bind it through a connection of its own org first",
            repo.owner, repo.name, conn.id
        ));
    }
    if let Some(other) = view.servers.iter().find(|c| !same_forge(c, conn)) {
        return Some(format!(
            "org `{org}` has connection `{}` to {}, another forge or host than {}; an \
             account of the same name there is not known to be the same account",
            other.id, other.base_url, conn.base_url
        ));
    }
    None
}

/// Why a global admin may **not** assign `view.conn` to `org`
/// (`PUT /v1/connections/{id}/org`), or `None` when they may: the base rule
/// ([`assign_base_refusal`]), and an Org that already exists must be served
/// by at least one connection (its bindings through this one count). An
/// Org whose connections are gone but whose secrets, members and policies
/// remain is not joined by name.
fn admin_assign_refusal(view: &scarab_forge::OrgAssignView, org: &str) -> Option<String> {
    if let Some(reason) = assign_base_refusal(view, org) {
        return Some(reason);
    }
    let served = !view.bindings.is_empty() || !view.servers.is_empty();
    if !served && view.org_exists {
        return Some(format!(
            "org `{org}` exists but no connection serves it, so nothing shows that the \
             account `{org}` on {} is the same account",
            view.conn.base_url
        ));
    }
    None
}

/// Why an installation delivery for account `org` (immutable id
/// `account_id`) may **not** assign `view.conn` to the Org of that name, or
/// `None` when it may: the base rule ([`assign_base_refusal`]), and an Org
/// that already exists is joined only when a connection already serving it
/// reaches the same forge with the same account id. A login can be renamed
/// and registered again by someone else; the id cannot. So an Org served
/// only by connections whose account id is unknown or different, by
/// another forge, or by none (its secrets, members or policies remain) is
/// not joined; the connection stays unassigned for a global admin. This
/// connection's own bindings prove nothing: an old re-sync could have put
/// them there.
fn delivery_assign_refusal(
    view: &scarab_forge::OrgAssignView,
    org: &str,
    account_id: Option<u64>,
) -> Option<String> {
    if let Some(reason) = assign_base_refusal(view, org) {
        return Some(reason);
    }
    if !view.org_exists && view.servers.is_empty() {
        return None;
    }
    let proven = account_id.is_some()
        && view.servers.iter().any(|c| {
            c.org.as_deref() == Some(org) && same_forge(c, &view.conn) && c.account_id == account_id
        });
    if proven {
        return None;
    }
    Some(format!(
        "org `{org}` exists and no connection serving it is to {} with the same account id \
         ({}), so nothing shows that this account `{org}` is the one the org was made for",
        view.conn.base_url,
        account_id.map_or_else(|| "unknown".to_string(), |id| id.to_string())
    ))
}

/// Inbound GitHub webhook ingest (ADR-0010, 0032, 0046): verify the HMAC
/// signature with the GitHub secret, guard against replays by delivery id,
/// register installation events' connections in the ForgeConnection registry
/// (their repos are only made available, see [`register_installation`]),
/// normalize the payload to a canonical [`Event`](scarab_forge::Event), and
/// durably create the triggered Runs. Unverified deliveries are rejected;
/// administrative events (e.g. `ping`) and events of a repo that is not
/// enabled are acknowledged and ignored.
#[utoipa::path(post, path = "/webhooks/github", summary = "GitHub webhook ingest (HMAC-verified)", responses((status = 202, description = "delivery accepted"), (status = 400, description = "malformed delivery, or no delivery id"), (status = 401, description = "bad signature"), (status = 409, description = "another try is processing this delivery; redeliver later"), (status = 502, description = "the forge could not be read, or a Pipeline was left undecided; the body names what ran, what did not and what is undecided; redeliver"), (status = 503, description = "too many deliveries running; redeliver later")))]
async fn github_webhook(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    // Verify HMAC-SHA256 over the raw body (ADR-0032). No secret configured =>
    // the endpoint is closed.
    let secret = st
        .github_webhook_secret
        .as_deref()
        .ok_or(ApiError::Unauthorized)?;
    let sig = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok());
    scarab_forge_github::verify_signature(secret, body.as_ref(), sig)
        .map_err(|_| ApiError::Unauthorized)?;

    let payload: serde_json::Value = serde_json::from_slice(body.as_ref())
        .map_err(|e| ApiError::BadRequest(format!("invalid JSON: {e}")))?;
    let delivery = scarab_forge::WebhookDelivery {
        id: header_str(&headers, "x-github-delivery"),
        event: header_str(&headers, "x-github-event"),
        signature: sig.map(str::to_string),
        payload,
    };

    require_delivery_id(&st, &delivery.id)?;
    let slot = delivery_slot(&st).await?;
    finish_delivery(slot, async move {
        let kind = scarab_forge::ForgeKind::GitHub;
        // Replay guard and try lease — only verified deliveries are
        // recorded (ADR-0046, ADR-0083 §7).
        let try_ = match start_delivery_try(&st, kind, &delivery.id).await? {
            TryStart::Duplicate => return Ok(duplicate_delivery()),
            TryStart::Run(t) => t,
        };
        let (answer, finished) = github_delivery(&st, &delivery, try_.as_ref()).await;
        end_delivery_try(&st, try_.as_ref(), finished).await;
        answer
    })
    .await
}

/// A verified GitHub delivery's work, and whether the delivery is finished
/// ([`ingest_event`]).
async fn github_delivery(
    st: &AppState,
    delivery: &scarab_forge::WebhookDelivery,
    try_: Option<&DeliveryTryState>,
) -> (
    Result<(StatusCode, Json<serde_json::Value>), ApiError>,
    bool,
) {
    let kind = scarab_forge::ForgeKind::GitHub;
    // Installation lifecycle → the connection's registration (ADR-0046).
    if let Some(sync) = scarab_forge_github::installation_sync(delivery) {
        let answer = match st.connections.as_ref() {
            Some(connections) => register_installation(st, connections.as_ref(), &sync).await,
            None => Ok((
                StatusCode::OK,
                Json(serde_json::json!({ "ignored": "no registry configured" })),
            )),
        };
        let finished = answer.is_ok();
        return (answer, finished);
    }
    let event = match scarab_forge_github::normalize(delivery) {
        Ok(e) => e,
        // Acknowledge-and-ignore events we don't act on (ping, unsupported).
        Err(scarab_forge::ForgeError::UnsupportedEvent(_)) => {
            return (
                Ok((StatusCode::OK, Json(serde_json::json!({ "ignored": true })))),
                true,
            );
        }
        // A supported event that starts nothing (a closed pull request, ...).
        Err(scarab_forge::ForgeError::Ignored(why)) => {
            return (
                Ok((StatusCode::OK, Json(serde_json::json!({ "ignored": why })))),
                true,
            );
        }
        Err(e) => return (Err(ApiError::BadRequest(e.to_string())), true),
    };
    ingest_event(st, event, kind, try_).await
}

/// Do a verified delivery's work in its own task and wait for it (ADR-0081
/// §7, git-bug 23e3a09). The work begins its try first
/// ([`start_delivery_try`]); while the try holds the delivery a redelivery
/// is answered 409, and once the delivery is finished it is answered
/// "duplicate delivery" (ADR-0083 §7). A forge that stops
/// waiting (GitHub after 10 seconds, Forgejo after its `DELIVER_TIMEOUT`)
/// closes the connection, and the HTTP server then drops the handler; in a
/// task of its own the work goes on, records the id, reads the Pipeline
/// files, asks for the changed files and creates the Runs, and only the wait
/// is dropped. Nothing is recorded before the task is spawned, so a handler
/// dropped earlier leaves nothing for a redelivery to trip on.
///
/// Two bounds keep the tasks in check. The task holds `slot`, one of
/// [`WEBHOOK_DELIVERY_SLOTS`] permits, until it ends: at most that many
/// deliveries run at once, and a delivery that cannot get a permit in
/// [`WEBHOOK_DELIVERY_SLOT_WAIT`] is answered 503 with nothing recorded
/// ([`delivery_slot`]). On shutdown, [`drain_webhook_deliveries`] waits a
/// bounded time for every permit, so the running deliveries finish.
async fn finish_delivery(
    slot: tokio::sync::OwnedSemaphorePermit,
    work: impl std::future::Future<Output = Result<(StatusCode, Json<serde_json::Value>), ApiError>>
        + Send
        + 'static,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let task = tokio::spawn(async move {
        let answer = work.await;
        drop(slot);
        answer
    });
    match task.await {
        Ok(answer) => answer,
        Err(e) => Err(ApiError::Internal(format!(
            "the delivery's task stopped: {e}"
        ))),
    }
}

/// Inbound Forgejo webhook ingest (ADR-0046): the second per-forge endpoint,
/// bound to the Forgejo adapter's verification (plain-hex
/// `X-Forgejo/Gitea-Signature`) and its own secret — no payload sniffing on a
/// shared endpoint. Same replay guard, same canonical vocabulary downstream.
#[utoipa::path(post, path = "/webhooks/forgejo", summary = "Forgejo webhook ingest (HMAC-verified)", responses((status = 202, description = "delivery accepted"), (status = 400, description = "malformed delivery, or no delivery id"), (status = 401, description = "bad signature"), (status = 409, description = "another try is processing this delivery; redeliver later"), (status = 502, description = "the forge could not be read, or a Pipeline was left undecided; the body names what ran, what did not and what is undecided; redeliver"), (status = 503, description = "too many deliveries running; redeliver later")))]
async fn forgejo_webhook(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let secret = st
        .forgejo_webhook_secret
        .as_deref()
        .ok_or(ApiError::Unauthorized)?;
    let sig = headers
        .get("x-forgejo-signature")
        .or_else(|| headers.get("x-gitea-signature"))
        .and_then(|v| v.to_str().ok());
    scarab_forge_forgejo::verify_signature(secret, body.as_ref(), sig)
        .map_err(|_| ApiError::Unauthorized)?;

    let payload: serde_json::Value = serde_json::from_slice(body.as_ref())
        .map_err(|e| ApiError::BadRequest(format!("invalid JSON: {e}")))?;
    let event_header = {
        let forgejo = header_str(&headers, "x-forgejo-event");
        if forgejo.is_empty() {
            header_str(&headers, "x-gitea-event")
        } else {
            forgejo
        }
    };
    let delivery_id = {
        let forgejo = header_str(&headers, "x-forgejo-delivery");
        if forgejo.is_empty() {
            header_str(&headers, "x-gitea-delivery")
        } else {
            forgejo
        }
    };
    let delivery = scarab_forge::WebhookDelivery {
        id: delivery_id,
        event: event_header,
        signature: sig.map(str::to_string),
        payload,
    };

    require_delivery_id(&st, &delivery.id)?;
    let slot = delivery_slot(&st).await?;
    finish_delivery(slot, async move {
        let kind = scarab_forge::ForgeKind::Forgejo;
        let try_ = match start_delivery_try(&st, kind, &delivery.id).await? {
            TryStart::Duplicate => return Ok(duplicate_delivery()),
            TryStart::Run(t) => t,
        };
        let (answer, finished) = match scarab_forge_forgejo::normalize(&delivery) {
            Ok(event) => ingest_event(&st, event, kind, try_.as_ref()).await,
            Err(scarab_forge::ForgeError::UnsupportedEvent(_)) => (
                Ok((StatusCode::OK, Json(serde_json::json!({ "ignored": true })))),
                true,
            ),
            Err(scarab_forge::ForgeError::Ignored(why)) => (
                Ok((StatusCode::OK, Json(serde_json::json!({ "ignored": why })))),
                true,
            ),
            Err(e) => (Err(ApiError::BadRequest(e.to_string())), true),
        };
        end_delivery_try(&st, try_.as_ref(), finished).await;
        answer
    })
    .await
}

fn header_str(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

/// How long an issued session stays valid (24h).
const SESSION_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// `POST /v1/auth/login` body: an OAuth/OIDC credential (e.g. a GitHub code).
#[derive(Debug, Deserialize, ToSchema)]
pub struct LoginRequest {
    pub credential: String,
    /// PKCE (RFC 7636) verifier, for an API/CLI client that ran its OWN
    /// authorize redirect and therefore holds one (ADR-0049 amendment). Absent
    /// = the pre-PKCE API shape, still accepted: this path never had a
    /// server-side browser flow to carry a verifier through.
    #[serde(default)]
    pub code_verifier: Option<String>,
    /// Which login provider issued `credential` (ADR-0069) — a provider id
    /// from `GET /v1/auth/providers`. Absent = the default provider.
    #[serde(default)]
    pub provider: Option<String>,
    /// The `redirect_uri` the client's own authorize request used, replayed
    /// at the token endpoint (RFC 6749 §4.1.3 — strict providers such as
    /// Authentik refuse the exchange without it).
    #[serde(default)]
    pub redirect_uri: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LoginResponse {
    pub session: String,
    /// The Principal's id.
    pub subject: String,
    /// The Principal's handle: what people read.
    pub handle: String,
    /// The session's CSRF token — browsers echo it in `x-csrf-token` on every
    /// mutation (also delivered as the readable `scarab_csrf` cookie).
    pub csrf: String,
}

/// Exchange an OAuth/OIDC credential for a Scarab session (ADR-0010, 0032):
/// authenticate to a forge-agnostic [`Principal`], mint a server-side
/// [`Session`], and return its id (also set as an httpOnly cookie).
#[utoipa::path(post, path = "/v1/auth/login", summary = "Exchange an OAuth credential for a session (API/CLI)", responses((status = 200, body = LoginResponse), (status = 401, description = "bad credential"), (status = 404, description = "login not configured")))]
async fn login(
    State(st): State<AppState>,
    Json(req): Json<LoginRequest>,
) -> Result<Response, ApiError> {
    let (Some(auth), Some(sessions)) = (st.auth.as_ref(), st.sessions.as_ref()) else {
        return Err(ApiError::NotFound); // login not configured
    };
    // A client that carries a verifier gets it replayed at the token endpoint;
    // otherwise this is exactly the pre-PKCE port call.
    let verifier = req.code_verifier.as_deref().filter(|v| !v.is_empty());
    let redirect_uri = req.redirect_uri.as_deref().filter(|r| !r.is_empty());
    // A named provider exchanges through itself. Unnamed: the default provider
    // — which is what the composition root wires as `auth` — refusing the
    // ambiguity when several are configured and none is the default.
    let principal = match req.provider.as_deref().filter(|p| !p.is_empty()) {
        Some(id) => {
            let oauth = st.oauth_provider(Some(id))?.ok_or(ApiError::NotFound)?;
            oauth
                .exchange(&req.credential, redirect_uri, verifier, None)
                .await
        }
        None => match st.oauth_provider(None)? {
            Some(oauth) if verifier.is_some() || redirect_uri.is_some() => {
                oauth
                    .exchange(&req.credential, redirect_uri, verifier, None)
                    .await
            }
            _ => auth.authenticate(&req.credential).await,
        },
    }
    .map_err(|e| {
        tracing::warn!(error = %e, "API login: credential exchange failed");
        ApiError::Unauthorized
    })?;
    let now = st.clock.now().await.0;
    // An API/CLI exchange: never a fresh browser login (ADR-0073 §2), even
    // though it also sets the browser cookies.
    let (session, csrf) = mint_session(principal.clone(), now, scarab_identity::LoginKind::Api);
    sessions
        .put(&session)
        .await
        .map_err(|_| ApiError::Unauthorized)?;

    let mut resp = (
        StatusCode::OK,
        Json(LoginResponse {
            session: session.id.clone(),
            handle: principal.handle().to_string(),
            subject: principal.subject,
            csrf: csrf.clone(),
        }),
    )
        .into_response();
    set_session_cookies(resp.headers_mut(), &session, &csrf);
    Ok(resp)
}

/// Mint a fresh [`Session`] (opaque id + CSRF token, 24h TTL), stamped with
/// when the login completed and how (ADR-0073 §2): `login_kind` is
/// [`scarab_identity::LoginKind::Browser`] for the OAuth callback and
/// [`scarab_identity::LoginKind::Api`] for the API/CLI exchange — only a
/// fresh browser login may enroll a first passkey.
///
/// Returns the CSRF token beside the session: the session keeps only its hash
/// (git-bug 51d6bcb), so this is the one place the plaintext exists — for the
/// cookie and the login response.
fn mint_session(
    principal: Principal,
    now_ms: i64,
    login_kind: scarab_identity::LoginKind,
) -> (Session, String) {
    let csrf = Uuid::new_v4().to_string();
    let session = Session {
        id: Uuid::new_v4().to_string(),
        principal,
        expires_at: now_ms + SESSION_TTL_MS,
        csrf_hash: scarab_identity::csrf_hash(&csrf),
        created_at: now_ms,
        login_kind,
    };
    (session, csrf)
}

/// Append the login cookies (ADR-0049): the session cookie is `HttpOnly` +
/// `Secure` + `SameSite=Lax` (script-unreadable); the CSRF cookie is
/// deliberately script-READABLE — the UI double-submits it as `x-csrf-token`,
/// which a cross-site attacker cannot do.
fn set_session_cookies(headers: &mut HeaderMap, session: &Session, csrf: &str) {
    for cookie in [
        format!(
            "scarab_session={}; HttpOnly; Secure; Path=/; SameSite=Lax",
            session.id
        ),
        format!("scarab_csrf={csrf}; Secure; Path=/; SameSite=Lax"),
    ] {
        if let Ok(v) = axum::http::HeaderValue::from_str(&cookie) {
            headers.append(axum::http::header::SET_COOKIE, v);
        }
    }
}

/// The one registered callback every provider and every flow (sign-in and
/// link) returns to. The authorize redirect and the token exchange must carry
/// it byte-for-byte alike (RFC 6749 §4.1.3), so both build it here.
fn oauth_callback_url(st: &AppState) -> String {
    format!("{}/v1/auth/callback", st.ui_url())
}

/// Where a login started on another loopback name than the UI URL's must go
/// first. The flow cookie is set on the host the login started on and the
/// provider returns to the UI URL's host: a login begun at
/// `http://127.0.0.1:8080` with the UI URL `http://localhost:8080` would
/// reach the callback without its cookie and fail. So such a login is sent
/// to the same path on the UI URL before anything is minted.
///
/// Only between loopback names, and only when the host NAMES differ: a
/// proxy that rewrites `Host` to an internal name never gets a redirect
/// (no loop), and the redirect's own request matches by name.
fn loopback_login_detour(
    st: &AppState,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
) -> Option<String> {
    fn host_name(authority: &str) -> String {
        let a = authority.trim().to_ascii_lowercase();
        match a.strip_prefix('[') {
            Some(v6) => format!("[{}]", v6.split(']').next().unwrap_or_default()),
            None => a.split(':').next().unwrap_or_default().to_string(),
        }
    }
    fn loopback(name: &str) -> bool {
        matches!(name, "localhost" | "127.0.0.1" | "[::1]")
    }
    let ui = st.ui_url();
    let ui_host = host_name(ui.split_once("://")?.1.split(['/', '?', '#']).next()?);
    let req_host = host_name(headers.get(axum::http::header::HOST)?.to_str().ok()?);
    if req_host == ui_host || !loopback(&req_host) || !loopback(&ui_host) {
        return None;
    }
    Some(match uri.query() {
        Some(q) => format!("{ui}/v1/auth/login?{q}"),
        None => format!("{ui}/v1/auth/login"),
    })
}

/// `GET /v1/auth/login` (ADR-0049): begin the browser OAuth flow — mint the
/// login secrets (`state` + PKCE verifier + OIDC nonce), keep them in one
/// HttpOnly cookie (10 min), and redirect to the provider's authorize endpoint
/// with the `state` echo and the S256 `code_challenge`.
#[utoipa::path(get, path = "/v1/auth/login", summary = "Begin the browser OAuth flow", params(("provider" = Option<String>, Query, description = "login provider id; default = the only, or the unqualified_ids, provider"), ("next" = Option<String>, Query, description = "a relative path to land on after the callback; default `/`")), responses((status = 302, description = "redirect to the provider with a state cookie"), (status = 400, description = "unknown provider, several and none named, or a `next` that is not a relative path"), (status = 404, description = "OAuth not configured")))]
async fn oauth_login_redirect(
    State(st): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let Some(provider) = st.oauth_provider(q.get("provider").map(String::as_str))? else {
        return Err(ApiError::NotFound);
    };
    if let Some(location) = loopback_login_detour(&st, &headers, &uri) {
        let mut resp = (StatusCode::FOUND, ()).into_response();
        if let Ok(v) = axum::http::HeaderValue::from_str(&location) {
            resp.headers_mut().insert(axum::http::header::LOCATION, v);
        }
        return Ok(resp);
    }
    // The provider rides in the state cookie, so every provider shares the one
    // registered callback URL (ADR-0069).
    // `?next=` (ADR-0073 §10): where the browser lands after the callback —
    // e.g. `scarab security setup` sends a fresh login straight to passkey
    // enrollment. Only a same-origin relative path is kept; anything else
    // is refused rather than silently dropped.
    let next = match q.get("next").filter(|n| !n.is_empty()) {
        Some(n) => oauth::safe_next(n)
            .ok_or_else(|| ApiError::BadRequest("`next` must be a relative path".into()))?,
        None => "",
    };
    let flow = oauth::LoginFlow::generate()
        .for_provider(provider.provider_id())
        .with_next(next);
    let location = provider.authorize_redirect(&oauth_callback_url(&st), &flow);
    let mut resp = (StatusCode::FOUND, ()).into_response();
    if let Ok(v) = axum::http::HeaderValue::from_str(&location) {
        resp.headers_mut().insert(axum::http::header::LOCATION, v);
    }
    // The verifier never leaves the server except in this HttpOnly cookie —
    // that is what makes the challenge on the redirect worth anything.
    let cookie = format!(
        "scarab_oauth_state={}; HttpOnly; Secure; Path=/; SameSite=Lax; Max-Age=600",
        flow.to_cookie()
    );
    if let Ok(v) = axum::http::HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(axum::http::header::SET_COOKIE, v);
    }
    Ok(resp)
}

/// `GET /v1/auth/callback?code&state` (ADR-0049): finish the browser OAuth
/// flow — verify the `state` echo against the cookie, exchange the code for a
/// [`Principal`], mint the PG session + CSRF token, and land on `/`.
#[utoipa::path(get, path = "/v1/auth/callback", summary = "Finish the browser OAuth flow", responses((status = 302, description = "session + CSRF cookies set; redirect to the login's `next`, else /"), (status = 401, description = "state mismatch or bad code")))]
async fn oauth_callback(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let (Some(auth), Some(sessions)) = (st.auth.as_ref(), st.sessions.as_ref()) else {
        return Err(ApiError::NotFound);
    };
    let (Some(code), Some(state)) = (q.get("code"), q.get("state")) else {
        return Err(ApiError::BadRequest("missing code/state".into()));
    };
    // The state cookie proves THIS browser started the flow (login-CSRF guard)
    // and carries the flow's PKCE verifier + expected nonce.
    let flow = cookie_value(&headers, "scarab_oauth_state")
        .as_deref()
        .and_then(oauth::LoginFlow::from_cookie);
    let Some(flow) = flow else {
        tracing::warn!("OAuth callback: no valid scarab_oauth_state cookie (expired, blocked, or a different browser)");
        return Err(ApiError::Unauthorized);
    };
    if flow.state != *state {
        tracing::warn!(provider = %flow.provider, "OAuth callback: state does not match the login cookie");
        return Err(ApiError::Unauthorized);
    }
    if !flow.link.is_empty() {
        return link_callback(&st, &headers, &flow, code).await;
    }
    // The OAuth provider is the one that can honour PKCE/nonce; a non-OAuth
    // authenticator (dev fakes) still goes through the port unchanged.
    let principal = match st.oauth_provider(Some(flow.provider.as_str()))? {
        Some(oauth) => {
            let redirect_uri = oauth_callback_url(&st);
            oauth
                .exchange(code, Some(&redirect_uri), flow.verifier(), flow.nonce())
                .await
        }
        None => auth.authenticate(code).await,
    }
    .map_err(|e| {
        tracing::warn!(provider = %flow.provider, error = %e, "OAuth callback: code exchange failed");
        ApiError::Unauthorized
    })?;
    let now = st.clock.now().await.0;
    let (session, csrf) = mint_session(principal, now, scarab_identity::LoginKind::Browser);
    sessions.put(&session).await.map_err(|e| {
        tracing::warn!(error = %e, "OAuth callback: could not store the new session");
        ApiError::Unauthorized
    })?;

    // Land where the login was started for (`?next=` on `GET
    // /v1/auth/login`, validated twice: when set and here), else `/`.
    let landing = oauth::safe_next(&flow.next).unwrap_or("/");
    let mut resp = (StatusCode::FOUND, ()).into_response();
    if let Ok(v) = axum::http::HeaderValue::from_str(landing) {
        resp.headers_mut().insert(axum::http::header::LOCATION, v);
    } else {
        resp.headers_mut().insert(
            axum::http::header::LOCATION,
            axum::http::HeaderValue::from_static("/"),
        );
    }
    set_session_cookies(resp.headers_mut(), &session, &csrf);
    // The one-shot state cookie is spent.
    if let Ok(v) = axum::http::HeaderValue::from_str(
        "scarab_oauth_state=; HttpOnly; Secure; Path=/; SameSite=Lax; Max-Age=0",
    ) {
        resp.headers_mut().append(axum::http::header::SET_COOKIE, v);
    }
    Ok(resp)
}

/// The hex SHA-256 of a session id — what a link flow's state cookie carries
/// (ADR-0069 §6) instead of the session id itself.
fn session_hash(sid: &str) -> String {
    scarab_identity::api_token_hash(sid)
}

/// The signed-in, cookie-borne session a link acts for, or a refusal. Linking
/// is a browser act on a person's own account: an API token cannot do it (it
/// is a narrowing of someone's authority, not them), and neither can a Bearer
/// session, which has no browser to come back through the callback.
async fn link_session(
    st: &AppState,
    headers: &HeaderMap,
    action: Action,
) -> Result<(String, Principal), ApiError> {
    let caller = authenticate(st, headers, action).await?;
    if caller.grant.is_some() {
        return Err(ApiError::Forbidden);
    }
    match session_id(headers) {
        Some((sid, AuthVia::Cookie)) => Ok((sid, caller.principal)),
        _ => Err(ApiError::Forbidden),
    }
}

/// `POST /v1/me/identities/link` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct LinkIdentityRequest {
    /// The login provider to link an account from (`GET /v1/auth/providers`).
    pub provider: String,
}

/// Where the browser goes to prove the account.
#[derive(Debug, Serialize, ToSchema)]
pub struct LinkIdentityResponse {
    pub authorize_url: String,
}

/// Begin linking another provider's account to the signed-in Principal
/// (ADR-0069 §6). A POST (so the CSRF double-submit applies) that returns the
/// authorize URL and plants a one-shot state cookie bound to THIS session; the
/// shared callback then attaches the proven account, or merges in a Principal
/// whose only way in it was. Never by email.
///
/// A merge of a Principal that holds passkeys also needs one of its passkeys:
/// the callback sends the browser to confirm it
/// (`…/merges/{id}`), and nothing changes until then.
#[utoipa::path(post, path = "/v1/me/identities/link", summary = "Begin linking another sign-in account", request_body = LinkIdentityRequest, responses((status = 200, body = LinkIdentityResponse), (status = 403, description = "not a browser session")))]
async fn begin_link_identity(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<LinkIdentityRequest>,
) -> Result<Response, ApiError> {
    let (sid, _) = link_session(&st, &headers, Action::Write).await?;
    let st = &st;
    let req = &req;
    st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let provider = st
        .oauth_provider(Some(&req.provider))?
        .ok_or(ApiError::NotFound)?;
    let flow = oauth::LoginFlow::generate().for_provider(provider.provider_id());
    // The flow lives no longer than the step-up window that authorised it.
    let expires_at = st.clock.now().await.0 + scarab_identity::STEP_UP_WINDOW_MS;
    // Enforced: a binding only this (guarded) POST can mint, over the
    // provider and the expiry too. Off: the bare session hash, as before —
    // the POST is unguarded then anyway.
    let link = match st.step_up.service() {
        Some(svc) => svc.link_binding(&flow.state, &session_hash(&sid), &flow.provider, expires_at),
        None => session_hash(&sid),
    };
    let flow = flow.for_link(&link, expires_at);
    let mut resp = Json(LinkIdentityResponse {
        authorize_url: provider.authorize_redirect(&oauth_callback_url(st), &flow),
    })
    .into_response();
    let cookie = format!(
        "scarab_oauth_state={}; HttpOnly; Secure; Path=/; SameSite=Lax; Max-Age=600",
        flow.to_cookie()
    );
    if let Ok(v) = axum::http::HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(axum::http::header::SET_COOKIE, v);
    }
    Ok(resp)
}

/// The callback half of a link (ADR-0069 §6). The session presenting the
/// callback must be the one that started it — the state cookie carries its
/// hash — so a code minted for one person cannot be landed in another's
/// account. Outcomes come back to the UI as a query parameter, not an error
/// page: this is a browser redirect, not an API call.
async fn link_callback(
    st: &AppState,
    headers: &HeaderMap,
    flow: &oauth::LoginFlow,
    code: &str,
) -> Result<Response, ApiError> {
    let (sid, principal) = link_session(st, headers, Action::Read).await?;
    // The link component must be the one the guarded link POST minted for
    // THIS flow, THIS session, THIS provider and THIS expiry (ADR-0073 §3:
    // identity links are a crown jewel, and the state cookie is unsigned
    // client input) — and the flow must not have outlived its step-up.
    let now = st.clock.now().await.0;
    let expires_at = flow.link_expires_at.unwrap_or(i64::MIN);
    // Step-up off: the binding is the bare session hash (the POST is
    // unguarded then).
    let binding = match st.step_up.service() {
        Some(svc) => svc.link_binding(&flow.state, &session_hash(&sid), &flow.provider, expires_at),
        None => session_hash(&sid),
    };
    let minted = scarab_identity::ct_eq(binding.as_bytes(), flow.link.as_bytes());
    if now > expires_at || !minted {
        if let Some(svc) = st.step_up.service() {
            let mut ev = step_up::event(
                scarab_identity::security_event_kind::STEP_UP_REFUSED,
                &principal.subject,
                "session:cookie".to_string(),
                None,
                now,
            );
            ev.op = Some("identity.link".to_string());
            ev.session_hash = Some(session_hash(&sid));
            ev.detail = serde_json::json!({
                "reason": "link flow not minted by the stepped-up POST, or expired",
            });
            svc.record(ev).await;
        }
        return Err(ApiError::Unauthorized);
    }
    let store = st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let provider = st
        .oauth_provider(Some(flow.provider.as_str()))?
        .ok_or(ApiError::NotFound)?;
    let identity = provider
        .exchange_identity(
            code,
            Some(&oauth_callback_url(st)),
            flow.verifier(),
            flow.nonce(),
        )
        .await
        .map_err(|e| {
            tracing::warn!(provider = %flow.provider, error = %e, "OAuth link callback: code exchange failed");
            ApiError::Unauthorized
        })?;
    let now = st.clock.now().await.0;
    let location = match store
        .link(
            &principal.subject,
            &identity,
            now,
            &scarab_identity::FoldedPasskey::Unproven,
        )
        .await
    {
        Ok(scarab_identity::LinkOutcome::Merged {
            from,
            removed_passkeys,
            ..
        }) => {
            record_removed_passkeys(st, &principal.subject, &from, &removed_passkeys, &sid, now)
                .await;
            // A flag, not the folded account's handle: a URL carries no
            // readable name (it lands in history and logs).
            format!(
                "/settings/profile?identity_linked={}&merged=1",
                flow.provider
            )
        }
        Ok(scarab_identity::LinkOutcome::NeedsFoldedPasskey { from, .. }) => {
            match start_identity_merge(st, &sid, &principal.subject, &from, &identity, now).await {
                Ok(id) => format!("/settings/profile?identity_merge={}", query_escape(&id)),
                Err(why) => format!(
                    "/settings/profile?identity_link_error={}",
                    query_escape(&why)
                ),
            }
        }
        Ok(_) => format!("/settings/profile?identity_linked={}", flow.provider),
        Err(scarab_identity::IdentityError::Conflict(why)) => {
            format!(
                "/settings/profile?identity_link_error={}",
                query_escape(&why)
            )
        }
        Err(e) => return Err(ApiError::BadRequest(e.to_string())),
    };
    let mut resp = (StatusCode::FOUND, ()).into_response();
    if let Ok(v) = axum::http::HeaderValue::from_str(&location) {
        resp.headers_mut().insert(axum::http::header::LOCATION, v);
    }
    if let Ok(v) = axum::http::HeaderValue::from_str(
        "scarab_oauth_state=; HttpOnly; Secure; Path=/; SameSite=Lax; Max-Age=0",
    ) {
        resp.headers_mut().append(axum::http::header::SET_COOKIE, v);
    }
    Ok(resp)
}

/// One `passkey.removed_on_merge` per passkey of `from` a link's merge
/// deleted (ADR-0079 §3), through the security-event log. Best-effort: the
/// merge has committed.
async fn record_removed_passkeys(
    st: &AppState,
    into: &str,
    from: &str,
    removed: &[String],
    sid: &str,
    now: i64,
) {
    let Some(svc) = st.step_up.service() else {
        if !removed.is_empty() {
            tracing::info!(
                from,
                into,
                passkeys = removed.len(),
                "identity link: merge removed passkeys"
            );
        }
        return;
    };
    for id in removed {
        let mut ev = step_up::event(
            scarab_identity::security_event_kind::PASSKEY_REMOVED_ON_MERGE,
            into,
            "session:cookie".to_string(),
            None,
            now,
        );
        ev.op = Some("identity.merge_confirm".to_string());
        ev.passkey_id = Some(id.clone());
        ev.session_hash = Some(session_hash(sid));
        ev.detail = serde_json::json!({ "from": from, "into": into });
        svc.record(ev).await;
    }
}

/// The proven sign-in a `merge` challenge carries until the merge is
/// confirmed (ADR-0079 §2): stored in the challenge's summary, bound to the
/// session that completed the OAuth round-trip.
#[derive(Debug, Serialize, Deserialize)]
struct PendingMerge {
    from: String,
    identity: scarab_identity::ProviderIdentity,
}

/// What the passkey assertion of a merge commits to: the folded Principal
/// and the sign-in that proved it. Each part is length-prefixed.
fn merge_digest(from: &str, identity: &scarab_identity::ProviderIdentity) -> [u8; 32] {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    for part in [
        "identity.merge",
        from,
        identity.provider.as_str(),
        identity.external_id.as_str(),
    ] {
        h.update((part.len() as u32).to_be_bytes());
        h.update(part.as_bytes());
    }
    h.finalize().into()
}

/// The callback found that the sign-in is the only one of `from`, who holds
/// passkeys: mint a `merge` challenge for this session that only a passkey
/// of `from` can answer, and return its id. `Err` is the reason shown to
/// the person when no such passkey can answer.
async fn start_identity_merge(
    st: &AppState,
    sid: &str,
    into: &str,
    from: &str,
    identity: &scarab_identity::ProviderIdentity,
    now: i64,
) -> Result<String, String> {
    let Some(svc) = st.step_up.service() else {
        return Err(format!(
            "that {} account is the only sign-in of `{from}`, which holds passkeys; merging it \
             needs one of them, and passkeys are off on this server, so an admin must merge it",
            identity.provider
        ));
    };
    let usable = svc
        .usable_passkeys(from)
        .await
        .map_err(|_| format!("could not read `{from}`'s passkeys; try the link again"))?;
    if usable.is_empty() {
        return Err(format!(
            "`{from}` holds passkeys that can no longer be used (suspected clones); an Owner \
             must reset them before it can be merged into you"
        ));
    }
    let pending = PendingMerge {
        from: from.to_string(),
        identity: identity.clone(),
    };
    let (row, _) = svc
        .mint_challenge(
            into,
            &session_hash(sid),
            scarab_identity::ChallengePurpose::Merge,
            Some(merge_digest(from, identity)),
            None,
            None,
            serde_json::to_value(&pending).ok(),
            now,
        )
        .await
        .map_err(|_| "could not start the merge; try the link again".to_string())?;
    Ok(row.id)
}

/// A merge waiting for a passkey of the Principal it folds in.
#[derive(Debug, Serialize, ToSchema)]
pub struct IdentityMergeDto {
    pub id: String,
    /// The Principal that would be folded into the caller.
    pub from: String,
    /// The sign-in that proved it: its provider and handle.
    pub provider: String,
    pub handle: String,
    /// How many usable passkeys `from` holds; one of them must answer.
    pub passkeys: usize,
    /// `PublicKeyCredentialRequestOptionsJSON`, allowing only `from`'s
    /// passkeys.
    #[schema(value_type = Object)]
    pub public_key: serde_json::Value,
    pub expires_at: i64,
}

/// The pending merge `id` of this session.
async fn pending_merge(
    st: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<(scarab_identity::WebauthnChallenge, PendingMerge), ApiError> {
    let svc = step_up::ceremony::service(st)?;
    let (caller, facts) = step_up::ceremony::browser_session(st, headers, Action::Read).await?;
    let now = st.clock.now().await.0;
    let row = svc
        .peek_challenge(id, &facts.id_hash, now)
        .await?
        .filter(|r| {
            r.purpose == scarab_identity::ChallengePurpose::Merge
                && r.principal == caller.principal.subject
        })
        .ok_or(ApiError::NotFound)?;
    let pending = row
        .summary
        .clone()
        .and_then(|v| serde_json::from_value::<PendingMerge>(v).ok())
        .ok_or(ApiError::NotFound)?;
    Ok((row, pending))
}

/// A merge started by an identity link that folds in a Principal holding
/// passkeys (ADR-0079 §2): who it folds in, and the WebAuthn options that
/// only that Principal's passkeys can answer. 404 once used or expired.
#[utoipa::path(
    get,
    path = "/v1/me/identities/merges/{id}",
    params(("id" = String, Path, description = "the merge id from the link callback")),
    summary = "A merge waiting for the merged account's passkey",
    responses(
        (status = 200, body = IdentityMergeDto),
        (status = 403, description = "not a browser session"),
        (status = 404, description = "no such pending merge in this session, used, or expired")
    )
)]
async fn identity_merge(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<IdentityMergeDto>, ApiError> {
    let svc = step_up::ceremony::service(&st)?;
    let (row, pending) = pending_merge(&st, &headers, &id).await?;
    let passkeys = svc.usable_passkeys(&pending.from).await?;
    let sent = step_up::sent_challenge(&row).ok_or(ApiError::NotFound)?;
    Ok(Json(IdentityMergeDto {
        id: row.id.clone(),
        from: pending.from,
        provider: pending.identity.provider,
        handle: pending.identity.handle,
        passkeys: passkeys.len(),
        public_key: svc.assertion_options(&sent, &passkeys),
        expires_at: row.expires_at,
    }))
}

/// `POST /v1/me/identities/merges/{id}` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ConfirmIdentityMergeRequest {
    /// The browser's `AuthenticationResponseJSON`, from a passkey of the
    /// Principal being merged in.
    #[schema(value_type = Object)]
    pub credential: serde_json::Value,
}

/// What a confirmed merge did.
#[derive(Debug, Serialize, ToSchema)]
pub struct IdentityMergedDto {
    /// The Principal folded into the caller; `null` when the sign-in was
    /// attached without a merge (its Principal let go of it since the link
    /// started) or already was the caller's.
    pub merged: Option<String>,
    /// How many of its passkeys the merge deleted.
    pub removed_passkeys: usize,
}

/// Confirm merge `id` with a passkey of the Principal it folds in (ADR-0079
/// §2). The challenge is spent before the assertion is checked. On success
/// the Principal is folded into the caller and its passkeys are deleted
/// (§3).
#[utoipa::path(
    post,
    path = "/v1/me/identities/merges/{id}",
    params(("id" = String, Path, description = "the merge id from the link callback")),
    request_body = ConfirmIdentityMergeRequest,
    summary = "Confirm a merge with the merged account's passkey",
    responses(
        (status = 200, body = IdentityMergedDto),
        (status = 400, description = "the merge is unknown, used, expired or another session's, or the passkey is not one of the merged account's (`code` names the check)"),
        (status = 403, description = "not a browser session"),
        (status = 409, description = "the sign-in or the merged account changed since the merge was started")
    )
)]
async fn confirm_identity_merge(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<ConfirmIdentityMergeRequest>,
) -> Result<Json<IdentityMergedDto>, ApiError> {
    let svc = step_up::ceremony::service(&st)?;
    let store = st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let (caller, facts) = step_up::ceremony::browser_session(&st, &headers, Action::Write).await?;
    let now = st.clock.now().await.0;
    let actor = caller.step_up_actor();
    let (row, sent) = svc
        .take_challenge(
            &id,
            &actor,
            &facts,
            &[scarab_identity::ChallengePurpose::Merge],
            now,
        )
        .await?;
    let pending = row
        .summary
        .and_then(|v| serde_json::from_value::<PendingMerge>(v).ok())
        .ok_or(ApiError::NotFound)?;
    let passkey = svc
        .verify_assertion_of(&actor, &facts, &pending.from, &sent, req.credential, now)
        .await?;
    let sid = facts.id.0.clone();
    match store
        .link(
            &caller.principal.subject,
            &pending.identity,
            now,
            &scarab_identity::FoldedPasskey::Proven(passkey.id),
        )
        .await
    {
        Ok(scarab_identity::LinkOutcome::Merged {
            from,
            from_handle,
            removed_passkeys,
        }) => {
            record_removed_passkeys(
                &st,
                &caller.principal.subject,
                &from,
                &removed_passkeys,
                &sid,
                now,
            )
            .await;
            Ok(Json(IdentityMergedDto {
                merged: Some(from_handle),
                removed_passkeys: removed_passkeys.len(),
            }))
        }
        // The folded Principal let go of the sign-in since the callback: the
        // link attached it (committed), or it already was the caller's.
        // Either way the sign-in is the caller's now (git-bug 1a81c63).
        Ok(
            scarab_identity::LinkOutcome::Attached | scarab_identity::LinkOutcome::AlreadyLinked,
        ) => Ok(Json(IdentityMergedDto {
            merged: None,
            removed_passkeys: 0,
        })),
        Ok(scarab_identity::LinkOutcome::NeedsFoldedPasskey { from_handle, .. }) => {
            Err(ApiError::Conflict(format!(
                "that passkey no longer belongs to `{from_handle}`; start the link again"
            )))
        }
        Err(scarab_identity::IdentityError::Conflict(why)) => Err(ApiError::Conflict(why)),
        Err(e) => Err(ApiError::BadRequest(e.to_string())),
    }
}

/// Percent-encode a query value (everything but RFC 3986 unreserved).
fn query_escape(v: &str) -> String {
    v.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Unlink the signed-in Principal's account on `provider` (ADR-0069 §6). The
/// roles imported through that account go FIRST, so a failure between the two
/// steps leaves less authority, never more. Refuses (409) to remove the last
/// way to sign in.
#[utoipa::path(delete, path = "/v1/me/identities/{provider}", summary = "Unlink a sign-in account", responses((status = 204, description = "unlinked"), (status = 409, description = "not linked, or the only way to sign in")))]
async fn unlink_identity(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(provider): Path<String>,
) -> Result<StatusCode, ApiError> {
    let (_, principal) = link_session(&st, &headers, Action::Write).await?;
    let store = st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let held = store
        .identities_of(&principal.subject)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    if !held.iter().any(|i| i.provider == provider) {
        return Err(ApiError::Conflict(format!(
            "no {provider} account is linked"
        )));
    }
    if held.len() == 1 {
        return Err(ApiError::Conflict(format!(
            "{provider} is your only way to sign in — link another account first"
        )));
    }
    if let Some(rbac) = st.rbac.as_ref() {
        rbac.drop_imports(&principal.subject, &provider)
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    }
    match store.unlink(&principal.subject, &provider).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(scarab_identity::IdentityError::Conflict(why)) => Err(ApiError::Conflict(why)),
        Err(e) => Err(ApiError::BadRequest(e.to_string())),
    }
}

/// One login provider, as the login page offers it.
#[derive(Debug, Serialize, ToSchema)]
pub struct AuthProviderDto {
    /// Pass as `provider` to `GET`/`POST /v1/auth/login`.
    pub id: String,
    /// The button label.
    pub name: String,
    /// The one used when a login names none.
    pub default: bool,
}

/// `GET /v1/auth/providers` (ADR-0069): the configured login providers, for
/// the login page. Unauthenticated by necessity — it is what you see before
/// you have signed in — and it carries nothing secret.
#[utoipa::path(get, path = "/v1/auth/providers", summary = "List login providers", responses((status = 200, body = [AuthProviderDto])))]
async fn auth_providers(State(st): State<AppState>) -> Json<Vec<AuthProviderDto>> {
    let default = st
        .oauth_provider(None)
        .ok()
        .flatten()
        .map(|p| p.provider_id().to_string());
    Json(
        st.oauth_providers
            .iter()
            .map(|p| AuthProviderDto {
                id: p.provider_id().to_string(),
                name: p.name().to_string(),
                default: default.as_deref() == Some(p.provider_id()),
            })
            .collect(),
    )
}

/// `POST /v1/auth/logout` (ADR-0049): revoke the presented session server-side
/// and expire the browser cookies. Exempt from the CSRF guard by design — the
/// worst a forged logout achieves is logging the victim out.
#[utoipa::path(post, path = "/v1/auth/logout", summary = "Revoke the session", responses((status = 204, description = "session revoked; cookies expired")))]
async fn logout(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let Some(sessions) = st.sessions.as_ref() else {
        return Err(ApiError::NotFound);
    };
    if let Some((sid, _)) = session_id(&headers) {
        sessions
            .delete(&sid)
            .await
            .map_err(|_| ApiError::Unauthorized)?;
    }
    let mut resp = StatusCode::NO_CONTENT.into_response();
    for cookie in [
        "scarab_session=; HttpOnly; Secure; Path=/; SameSite=Lax; Max-Age=0",
        "scarab_csrf=; Secure; Path=/; SameSite=Lax; Max-Age=0",
    ] {
        if let Ok(v) = axum::http::HeaderValue::from_str(cookie) {
            resp.headers_mut().append(axum::http::header::SET_COOKIE, v);
        }
    }
    Ok(resp)
}

// ---------------------------------------------------------------------------
// Role bindings (ADR-0049 C2): native grants/revokes + forge-permission import.
// ---------------------------------------------------------------------------

/// `PUT /v1/orgs/{org}/bindings` body — a native grant. `project` absent =
/// org-scoped (inherits down to every project of the org).
#[derive(Debug, Deserialize, ToSchema)]
pub struct BindingRequest {
    /// The person: a handle (`github:alice`) or a Principal id (ADR-0080).
    pub subject: String,
    /// `viewer` | `member` | `admin` | `owner`.
    pub role: String,
    #[serde(default)]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BindingQuery {
    subject: String,
    #[serde(default)]
    project: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BindingDto {
    /// The Principal's id: what a member's URL carries.
    pub id: String,
    /// The Principal's handle (`github:alice`): what people read and type.
    pub handle: String,
    pub role: String,
    /// Empty = org-scoped.
    pub project: String,
    /// The Principal's display name, when the identity store knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// `false` = created by a forge import and not signed into yet — the
    /// Members panel's "not signed in yet". Absent when the store does not
    /// know the subject.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claimed: Option<bool>,
    /// Who wrote the binding: `native` (granted in Scarab, which a forge
    /// re-sync never changes) or `import` (seeded from the forge's
    /// collaborators, which a re-sync refreshes or removes). Set on the org
    /// listing; absent on an import's response, which lists what the forge
    /// gave and not what each row holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// `POST /v1/repos/{org}/{repo}/bindings/import` body: the forge users whose
/// repo permissions to import as seed bindings.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ImportBindingsRequest {
    /// Forge logins to import, as a filter over the collaborator list. Empty
    /// or absent = everyone, which is a re-sync (ADR-0069 §5).
    #[serde(default)]
    pub subjects: Vec<String>,
}

fn parse_role(s: &str) -> Result<scarab_identity::Role, ApiError> {
    Ok(match s {
        "viewer" => scarab_identity::Role::Viewer,
        "member" => scarab_identity::Role::Member,
        "admin" => scarab_identity::Role::Admin,
        "owner" => scarab_identity::Role::Owner,
        other => {
            return Err(ApiError::BadRequest(format!(
                "unknown role `{other}` (want viewer|member|admin|owner)"
            )))
        }
    })
}

fn role_name(r: scarab_identity::Role) -> &'static str {
    match r {
        scarab_identity::Role::Viewer => "viewer",
        scarab_identity::Role::Member => "member",
        scarab_identity::Role::Admin => "admin",
        scarab_identity::Role::Owner => "owner",
    }
}

/// List an org's live bindings (org- and project-scoped). Administer.
#[utoipa::path(get, path = "/v1/orgs/{org}/bindings", summary = "List an org's role bindings", responses((status = 200, body = [BindingDto]), (status = 403, description = "not an org admin")))]
async fn list_bindings(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<BindingDto>>, ApiError> {
    let scope = scarab_identity::Scope::Org(org.clone());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let rbac = st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let bindings = rbac
        .bindings(&org)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let people = st
        .people(bindings.iter().map(|(b, _)| b.subject.as_str()))
        .await;
    Ok(Json(
        bindings
            .into_iter()
            .map(|(b, origin)| binding_dto(&people, b, Some(origin)))
            .collect(),
    ))
}

/// One binding row as the API returns it, its person looked up in `people`.
fn binding_dto(
    people: &people::People,
    b: scarab_identity::Binding,
    origin: Option<scarab_identity::BindingOrigin>,
) -> BindingDto {
    let person = people.person(&b.subject);
    BindingDto {
        claimed: people.get(&b.subject).map(|r| r.claimed_at.is_some()),
        id: person.id,
        handle: person.handle,
        display_name: person.display_name,
        origin: origin.map(|o| {
            match o {
                scarab_identity::BindingOrigin::Native => "native",
                scarab_identity::BindingOrigin::Import => "import",
            }
            .to_string()
        }),
        role: role_name(b.role).to_string(),
        project: match b.scope {
            scarab_identity::Scope::Org(_) => String::new(),
            scarab_identity::Scope::Project { name, .. } => name,
        },
    }
}

/// `GET /v1/orgs/{org}/members/{id}`: one person and the roles they hold in
/// the org. The member page reads this by the Principal's id.
#[derive(Debug, Serialize, ToSchema)]
pub struct MemberDto {
    pub id: String,
    pub handle: String,
    pub display_name: Option<String>,
    /// `false` = created by a forge import, not signed into yet. Absent
    /// when no identity store knows them.
    pub claimed: Option<bool>,
    /// Their bindings in the org, org scope first, then by repository.
    pub bindings: Vec<BindingDto>,
}

/// One member of an org, by Principal id (ADR-0080 §5). Administer. A
/// Principal with no binding in the org is still returned, with no
/// bindings, so the page can say so; an id no Principal holds is a 404.
#[utoipa::path(get, path = "/v1/orgs/{org}/members/{id}", summary = "One member of an org and their roles", params(("org" = String, Path, description = "org"), ("id" = String, Path, description = "the Principal's id")), responses((status = 200, body = MemberDto), (status = 403, description = "not an org admin"), (status = 404, description = "no such Principal")))]
async fn get_member(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<MemberDto>, ApiError> {
    let scope = scarab_identity::Scope::Org(org.clone());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let rbac = st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let record = match st.identities.as_ref() {
        Some(store) => Some(
            store
                .principal(&id)
                .await
                .map_err(|e| ApiError::BadRequest(e.to_string()))?
                .ok_or(ApiError::NotFound)?,
        ),
        None => None,
    };
    let bindings = rbac
        .bindings(&org)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let people = st.people([id.as_str()]).await;
    let mut mine: Vec<BindingDto> = bindings
        .into_iter()
        .filter(|(b, _)| b.subject == id)
        .map(|(b, origin)| binding_dto(&people, b, Some(origin)))
        .collect();
    mine.sort_by(|a, b| a.project.cmp(&b.project));
    if record.is_none() && mine.is_empty() {
        return Err(ApiError::NotFound);
    }
    let person = people.person(&id);
    Ok(Json(MemberDto {
        id: person.id,
        handle: person.handle,
        display_name: person.display_name,
        claimed: record.map(|r| r.claimed_at.is_some()),
        bindings: mine,
    }))
}

/// Natively grant `subject` a role in the org (or one of its projects).
/// Native bindings are authoritative — no import ever overwrites them.
#[utoipa::path(put, path = "/v1/orgs/{org}/bindings", summary = "Natively grant a role", responses((status = 204, description = "granted")))]
async fn put_binding(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Json(req): Json<BindingRequest>,
) -> Result<StatusCode, ApiError> {
    let org_scope = scarab_identity::Scope::Org(org.clone());
    authorize_scoped(&st, &headers, Action::Administer, Some(&org_scope)).await?;
    let rbac = st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    if req.subject.is_empty() {
        return Err(ApiError::BadRequest("subject is required".into()));
    }
    let binding = scarab_identity::Binding {
        subject: resolve_typed_subject(&st, &req.subject).await?,
        scope: match req.project.filter(|p| !p.is_empty()) {
            Some(name) => scarab_identity::Scope::Project { org, name },
            None => org_scope,
        },
        role: parse_role(&req.role)?,
    };
    note_org(&st, binding.scope.org()).await?;
    rbac.grant(&binding, scarab_identity::BindingOrigin::Native)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

/// An admin-typed subject → the Principal id it names (ADR-0069 §3,
/// ADR-0080 §2): a handle or an id, a handle matched exactly or, when exactly
/// one does, ignoring case; a merged Principal follows to its target; a
/// string no Principal holds is refused. Granting to one would hand the role
/// to whoever next produced that string at sign-in — the recycled-login
/// takeover, re-opened for every pre-assigned surface.
async fn resolve_typed_subject(st: &AppState, subject: &str) -> Result<String, ApiError> {
    let Some(store) = st.identities.as_ref() else {
        return Ok(subject.to_string());
    };
    scarab_identity::resolve_principal(store.as_ref(), subject)
        .await
        .map_err(|e| match e {
            scarab_identity::IdentityError::Conflict(why) => ApiError::BadRequest(why),
            e => ApiError::BadRequest(e.to_string()),
        })?
        .ok_or_else(|| {
            ApiError::BadRequest(format!(
                "`{subject}` is not a Scarab user. They must sign in once, or be imported \
                 from the forge (POST /v1/repos/{{org}}/{{repo}}/bindings/import), before \
                 a role or an approval can name them (ADR-0069)"
            ))
        })
}

/// `GET /v1/orgs/{org}/principals?q=` query.
#[derive(Debug, Deserialize)]
struct PrincipalQuery {
    #[serde(default)]
    q: String,
}

/// One linked identity of a [`PrincipalDto`].
#[derive(Debug, Serialize, ToSchema)]
pub struct PrincipalIdentityDto {
    pub provider: String,
    /// The person's handle there today (login / email) — display only.
    pub handle: String,
}

/// A Principal, as the grant/approver typeahead offers it.
#[derive(Debug, Serialize, ToSchema)]
pub struct PrincipalDto {
    /// The Principal's id: what a grant or an approver entry
    /// stores, and what a URL carries.
    pub id: String,
    /// What a grant or an approver entry is typed as.
    pub handle: String,
    pub display_name: Option<String>,
    /// `false` = created by a forge import, not signed into yet.
    pub claimed: bool,
    pub identities: Vec<PrincipalIdentityDto>,
}

/// Search Principals for the grant/approver typeahead (ADR-0069 §3). Principals
/// are install-wide, so this is Administer-gated and capped: an org admin needs
/// to find someone who holds no role here yet, which no org-scoped list could
/// contain.
#[utoipa::path(get, path = "/v1/orgs/{org}/principals", summary = "Search users for a grant or approver entry", params(("q" = String, Query, description = "handle prefix, or a display-name fragment")), responses((status = 200, body = [PrincipalDto]), (status = 403, description = "not an org admin")))]
async fn search_principals(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    axum::extract::Query(q): axum::extract::Query<PrincipalQuery>,
) -> Result<Json<Vec<PrincipalDto>>, ApiError> {
    let org_scope = scarab_identity::Scope::Org(org);
    authorize_scoped(&st, &headers, Action::Administer, Some(&org_scope)).await?;
    let store = st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let q = q.q.trim();
    if q.is_empty() {
        return Ok(Json(Vec::new()));
    }
    let found = store
        .search(q, PRINCIPAL_SEARCH_LIMIT)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    Ok(Json(
        found
            .into_iter()
            .map(|m| PrincipalDto {
                id: m.id,
                handle: m.handle,
                display_name: m.display_name,
                claimed: m.claimed,
                identities: m
                    .identities
                    .into_iter()
                    .map(|i| PrincipalIdentityDto {
                        provider: i.provider,
                        handle: i.handle,
                    })
                    .collect(),
            })
            .collect(),
    ))
}

/// A typeahead shows a handful; more is enumeration, not search.
const PRINCIPAL_SEARCH_LIMIT: usize = 20;

/// Natively revoke `subject`'s binding at the scope — a durable tombstone a
/// later forge import cannot resurrect.
#[utoipa::path(delete, path = "/v1/orgs/{org}/bindings", summary = "Natively revoke a role - a durable tombstone", responses((status = 204, description = "revoked")))]
async fn delete_binding(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    axum::extract::Query(q): axum::extract::Query<BindingQuery>,
) -> Result<StatusCode, ApiError> {
    let org_scope = scarab_identity::Scope::Org(org.clone());
    authorize_scoped(&st, &headers, Action::Administer, Some(&org_scope)).await?;
    let rbac = st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let scope = match q.project.filter(|p| !p.is_empty()) {
        Some(name) => scarab_identity::Scope::Project { org, name },
        None => org_scope,
    };
    // A handle or an id (ADR-0080 §2); the row is keyed by the id.
    let subject = resolve_typed_subject(&st, &q.subject).await?;
    rbac.revoke(&subject, &scope)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Import the repo's forge collaborators as **seed** bindings (ADR-0049,
/// re-founded on pinned identities by ADR-0069 §5): admin→Admin, write→Member,
/// read→Viewer, none→skipped.
///
/// Each collaborator is resolved by the forge's **immutable** user id through
/// the login provider that IS this forge (`forge_url` = the connection's
/// `base_url`). Someone nobody has signed in as yet becomes an unclaimed
/// Principal holding exactly that identity — so whoever later signs in with
/// that forge account claims these roles, and a stranger who takes over the
/// login does not.
///
/// With no `subjects` filter this is a **re-sync**: an import row at this
/// Project for someone the forge no longer lists is deleted. Only on a complete
/// listing — any failed page fails the call and writes nothing. Native grants
/// and native revokes are never touched, and authorization keeps reading only
/// native storage: the forge is consulted here, not on the authz hot path.
#[utoipa::path(post, path = "/v1/repos/{org}/{repo}/bindings/import", summary = "Seed (and re-sync) bindings from forge collaborators", responses((status = 200, body = [BindingDto]), (status = 409, description = "no login provider is associated with this repo's forge"), (status = 501, description = "the forge adapter cannot list collaborators")))]
async fn import_bindings(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    Json(req): Json<ImportBindingsRequest>,
) -> Result<Json<Vec<BindingDto>>, ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let rbac = st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let identities = st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let forge = st
        .forge
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no forge configured".into()))?;
    let connections = st
        .connections
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no forge connections configured".into()))?;
    let repo_ref = scarab_forge::RepoRef {
        owner: org.clone(),
        name: repo.clone(),
    };

    // Which forge serves this repo, and which login provider's identities are
    // accounts on it.
    let resolved = connections
        .resolve(&repo_ref)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .ok_or_else(|| {
            ApiError::BadRequest(format!("{org}/{repo} is not bound to a forge connection"))
        })?;
    let base_url = resolved.connection.base_url.trim_end_matches('/');
    let provider = st
        .oauth_providers
        .iter()
        .find(|p| p.forge_url() == Some(base_url))
        .ok_or_else(|| {
            ApiError::Conflict(format!(
                "no login provider is associated with the forge at {base_url}, so imported \
                 roles could never be signed into. Set SCARAB_OAUTH_FORGE_URL (or `forge_url` \
                 on a SCARAB_OAUTH_PROVIDERS entry) to {base_url} on the provider whose \
                 accounts are this forge's (ADR-0069)"
            ))
        })?;

    let listed = match forge.list_collaborators(&repo_ref).await {
        Ok(people) => people,
        Err(scarab_forge::ForgeError::Unsupported(what)) => {
            return Err(ApiError::NotImplemented(format!(
                "this forge adapter does not support {what}"
            )))
        }
        Err(e) => return Err(ApiError::BadRequest(format!("forge collaborators: {e}"))),
    };
    let filtered = !req.subjects.is_empty();
    let now = st.clock.now().await.0;
    let mut seeds: Vec<(String, scarab_identity::Role)> = Vec::new();
    for c in &listed {
        if filtered
            && !req
                .subjects
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&c.login))
        {
            continue;
        }
        let role = if c.permissions.admin {
            scarab_identity::Role::Admin
        } else if c.permissions.write {
            scarab_identity::Role::Member
        } else if c.permissions.read {
            scarab_identity::Role::Viewer
        } else {
            continue; // listed, but no access — nothing to seed
        };
        let identity = scarab_identity::ProviderIdentity {
            provider: provider.provider_id().to_string(),
            external_id: c.external_id.clone(),
            handle: c.login.clone(),
            email: None,
            email_verified: false,
            display_name: None,
        };
        let principal = identities
            .pin(
                &identity,
                &provider.base_handle_for_forge_account(&identity),
                provider.placeholder_rule(),
                now,
            )
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?
            .id;
        match seeds.iter_mut().find(|(s, _)| *s == principal) {
            Some((_, r)) => *r = (*r).max(role),
            None => seeds.push((principal, role)),
        }
    }
    // Prune only on an unfiltered, non-empty listing: a filter is not a claim
    // about everyone else, and an empty list from a forge that always lists at
    // least the repo's owner is a broken answer, not a mass offboarding.
    let prune = !filtered && !listed.is_empty();
    rbac.import_seeds(&scope, provider.provider_id(), &seeds, prune)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let people = st.people(seeds.iter().map(|(s, _)| s.as_str())).await;
    Ok(Json(
        seeds
            .into_iter()
            .map(|(subject, role)| {
                binding_dto(
                    &people,
                    scarab_identity::Binding {
                        subject,
                        scope: scope.clone(),
                        role,
                    },
                    None,
                )
            })
            .collect(),
    ))
}

// ---------------------------------------------------------------------------
// Issued API tokens (ADR-0049 amendment): the credential a machine can hold.
//
// Every client surface for one already existed — `scarab-cli` takes `--token` /
// `SCARAB_TOKEN` and sends a Bearer header, and `authenticate` already exempts
// Bearer from CSRF because such a caller presents its credential explicitly.
// What was missing was a credential that is not a 24h browser session id.
// ---------------------------------------------------------------------------

/// `POST /v1/orgs/{org}/tokens` body. Every field is required on purpose: a
/// credential with no verb and no expiry is the shape this repo already learned
/// not to mint twice.
#[derive(Debug, Deserialize, ToSchema)]
pub struct MintTokenRequest {
    /// Human label — what makes the token revocable in practice. "demo
    /// keepalive", "amy's laptop".
    pub name: String,
    /// Project within the org to scope the token to. Absent = the whole org,
    /// inheriting down to its projects exactly as an org binding does.
    #[serde(default)]
    pub project: Option<String>,
    /// The **ceiling**: `viewer` | `member` | `admin` | `owner`. Never more than
    /// the minter holds in this scope, and capped again at each request by what
    /// the owner holds *then*.
    pub role: String,
    /// Lifetime in days, `1..=365`. No default and no "never".
    pub expires_in_days: u32,
    /// The ApiOperations the token may use (`run.read`, `step.logs.read`,
    /// `repo.dispatch`, …). Absent: every operation its role and scope
    /// allow. Present: every other request is refused. At least one, each
    /// an operation an API token can perform.
    #[serde(default)]
    pub operations: Option<Vec<String>>,
}

/// `POST /v1/me/tokens` body: [`MintTokenRequest`] plus the org, which the
/// personal route cannot take from its path.
#[derive(Debug, Deserialize, ToSchema)]
pub struct MintOwnTokenRequest {
    /// The org the token is scoped to (or the org of its project).
    pub org: String,
    /// Human label — what makes the token revocable in practice.
    pub name: String,
    /// Project within the org to scope the token to. Absent = the whole org.
    #[serde(default)]
    pub project: Option<String>,
    /// The **ceiling**: `viewer` | `member` | `admin` | `owner`, never more
    /// than the caller holds in this scope.
    pub role: String,
    /// Lifetime in days, `1..=365`.
    pub expires_in_days: u32,
    /// The ApiOperations the token may use; absent for every operation its
    /// role and scope allow. See [`MintTokenRequest::operations`].
    #[serde(default)]
    pub operations: Option<Vec<String>>,
}

/// The mint response — the **only** place the plaintext ever appears.
#[derive(Debug, Serialize, ToSchema)]
pub struct MintedTokenDto {
    /// The credential. Returned once, here. Scarab keeps only its SHA-256, so
    /// this exact string cannot be recovered from the database, from a backup,
    /// or by any later API call: a lost token is re-minted, never re-read.
    pub token: String,
    /// The token's record, for immediate display in the list it just joined.
    pub record: ApiTokenDto,
}

/// One issued token, as the API describes it — record only, never the secret.
#[derive(Debug, Serialize, ToSchema)]
pub struct ApiTokenDto {
    pub id: String,
    pub name: String,
    /// The id of the Principal who holds the token and whose live authority
    /// bounds it.
    pub owner_subject: String,
    /// That Principal, as people read it.
    pub owner: people::PersonDto,
    pub org: String,
    /// `None` for an org-scoped token.
    pub project: Option<String>,
    /// The granted ceiling, not the effective role — what the token can do
    /// depends on what its owner holds at the moment of each request.
    pub role: String,
    /// Who minted it: a Principal's handle.
    pub created_by: String,
    /// Unix-ms.
    pub created_at: i64,
    /// Unix-ms.
    pub expires_at: i64,
    /// Unix-ms of the last request that presented it, written back at most once
    /// a minute. `None` means it has never been used.
    pub last_used_at: Option<i64>,
    /// How many requests have presented it. Approximate: calls are counted in
    /// memory and written in batches, so the count can lag by up to a minute,
    /// and a server that stops loses the calls it had not written yet.
    pub use_count: u64,
    /// Unix-ms revocation, or `None` while it is live.
    pub revoked_at: Option<i64>,
    /// `issued`: a token a person minted (an API token).
    pub kind: String,
    /// The ApiOperations it may use. `None`: every operation its role and
    /// scope allow.
    pub operations: Option<Vec<String>>,
}

impl From<scarab_identity::ApiToken> for ApiTokenDto {
    fn from(t: scarab_identity::ApiToken) -> Self {
        let (org, project) = match &t.scope {
            scarab_identity::Scope::Org(org) => (org.clone(), None),
            scarab_identity::Scope::Project { org, name } => (org.clone(), Some(name.clone())),
        };
        Self {
            id: t.id,
            name: t.name,
            owner: people::PersonDto {
                id: t.owner_subject.clone(),
                handle: t.owner_subject.clone(),
                display_name: None,
            },
            owner_subject: t.owner_subject,
            org,
            project,
            role: role_name(t.role).to_string(),
            created_by: t.created_by,
            created_at: t.created_at,
            expires_at: t.expires_at,
            last_used_at: t.last_used_at,
            use_count: t.use_count,
            revoked_at: t.revoked_at,
            kind: t.kind.as_str().to_string(),
            operations: t.operations,
        }
    }
}

impl people::ShowsPeople for ApiTokenDto {
    fn refs(&self) -> Vec<&str> {
        vec![&self.owner_subject, &self.created_by]
    }
    fn show(&mut self, people: &people::People) {
        self.owner = people.person(&self.owner_subject);
        people.show_one(&mut self.created_by);
    }
}

impl people::ShowsPeople for MintedTokenDto {
    fn refs(&self) -> Vec<&str> {
        self.record.refs()
    }
    fn show(&mut self, people: &people::People) {
        self.record.show(people);
    }
}

const MS_PER_DAY: i64 = 24 * 60 * 60 * 1000;

/// Mint a personal API token: owned by the caller, scoped to `org` (or one of
/// its projects). Kept for clients built before `POST /v1/me/tokens`; it does
/// exactly what that route does, with the org taken from the path.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/tokens",
    params(("org" = String, Path, description = "org the token is scoped to")),
    request_body = MintTokenRequest,
    summary = "Mint a personal API token in an org - the plaintext is returned ONCE",
    responses(
        (status = 201, body = MintedTokenDto),
        (status = 400, description = "bad role, name, or lifetime, or the role exceeds the minter's"),
        (status = 403, description = "the caller holds no role in the target scope, or is itself a token"),
        (status = 404, description = "API tokens not configured")
    )
)]
async fn mint_api_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Json(req): Json<MintTokenRequest>,
) -> Result<Response, ApiError> {
    mint_personal_token(&st, &headers, org, req).await
}

/// Mint a personal API token: owned by the caller, scoped to one org or one
/// project, with a role ceiling no higher than the caller holds there. The
/// plaintext is returned **once**, here.
#[utoipa::path(
    post,
    path = "/v1/me/tokens",
    request_body = MintOwnTokenRequest,
    summary = "Mint a personal API token - the plaintext is returned ONCE",
    responses(
        (status = 201, body = MintedTokenDto),
        (status = 400, description = "bad role, name, or lifetime, or the role exceeds the minter's"),
        (status = 403, description = "the caller holds no role in the target scope, or is itself a token"),
        (status = 404, description = "API tokens not configured")
    )
)]
async fn mint_own_api_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<MintOwnTokenRequest>,
) -> Result<Response, ApiError> {
    let MintOwnTokenRequest {
        org,
        name,
        project,
        role,
        expires_in_days,
        operations,
    } = req;
    if org.trim().is_empty() {
        return Err(ApiError::BadRequest("token `org` must not be empty".into()));
    }
    mint_personal_token(
        &st,
        &headers,
        org,
        MintTokenRequest {
            name,
            project,
            role,
            expires_in_days,
            operations,
        },
    )
    .await
}

/// The one mint path behind both routes. Any human may mint a token for
/// themselves, up to the role they hold in its scope; there is no separate
/// "may issue tokens" permission yet (the org issuance policy is not built).
async fn mint_personal_token(
    st: &AppState,
    headers: &HeaderMap,
    org: String,
    req: MintTokenRequest,
) -> Result<Response, ApiError> {
    let store = st.api_tokens.as_ref().ok_or(ApiError::NotFound)?.clone();
    let scope = match req.project.as_deref().filter(|p| !p.is_empty()) {
        Some(project) => scarab_identity::Scope::Project {
            org: org.clone(),
            name: project.to_string(),
        },
        None => scarab_identity::Scope::Org(org.clone()),
    };

    let caller = authenticate(st, headers, Action::Write).await?;
    // A token may not mint tokens. Without this, "every token expires" is a
    // story rather than a property: a token could mint its own successor
    // forever, and the expiry that makes this credential safe to hand to a
    // machine would bound nothing at all. Issuance stays an act a human
    // performs.
    if caller.grant.is_some() {
        return Err(ApiError::Forbidden);
    }

    let name = req.name.trim();
    if name.is_empty() {
        return Err(ApiError::BadRequest(
            "token `name` must not be empty".into(),
        ));
    }
    if req.expires_in_days == 0 || req.expires_in_days > scarab_identity::MAX_API_TOKEN_DAYS {
        return Err(ApiError::BadRequest(format!(
            "`expires_in_days` must be 1..={} — a token with no expiry is the one shape this credential must never take",
            scarab_identity::MAX_API_TOKEN_DAYS
        )));
    }
    let role = parse_role(&req.role)?;
    let operations = token_operation_list(req.operations)?;

    // Least privilege, enforced at mint: the grant may not exceed what the
    // minter holds in this scope. The easy implementation — clone the minter's
    // principal into the row, exactly as `sessions` denormalises it — is
    // precisely the one that yields permanent Owner credentials nobody can
    // scope down afterwards.
    //
    // Bounded by what the TOKEN will be able to re-derive per request — see
    // `token_owner_roles` — not by what the minter's session happens to carry.
    // The two differ, and using the session's view here would mint credentials
    // that pass this check and then hold nothing at all: a minter whose only
    // authority is a login-time snapshot is told so HERE, with the fix in the
    // message, instead of walking away with a dead token.
    let owner_view = Principal {
        subject: caller.principal.subject.clone(),
        handle: String::new(),
        display_name: None,
        roles: token_owner_roles(st, &caller.principal.subject).await,
    };
    match live_role_in(st, &owner_view, &scope).await? {
        Some(held) if held >= role => {}
        Some(held) => {
            return Err(ApiError::BadRequest(format!(
                "cannot mint a `{}` token: you hold `{}` in this scope, and a token may not exceed its minter",
                role_name(role),
                role_name(held)
            )))
        }
        // Someone whose session snapshot administers everything (the C1
        // bootstrap owner before any binding exists) is told how to fix it.
        None if caller.may_globally(Action::Administer) => {
            return Err(ApiError::BadRequest(
                "cannot mint a token here: you hold no role binding in this scope — grant yourself one on the org or project first (PUT /v1/orgs/{org}/bindings)".into(),
            ))
        }
        // Everyone else holds nothing here, and that is a refusal.
        None => return Err(ApiError::Forbidden),
    }

    let now = st.clock.now().await.0;
    // The random half of minting lives HERE, at the composition root: a CSPRNG
    // is I/O, so `scarab-identity` — which owns the hash and the authority math
    // — cannot mint a token it is able to verify (ADR-0031).
    let plaintext = format!(
        "{}{}",
        scarab_identity::API_TOKEN_PREFIX,
        random_token_secret()
    );
    let token = scarab_identity::ApiToken {
        id: Uuid::new_v4().to_string(),
        name: name.to_string(),
        owner_subject: caller.principal.subject.clone(),
        scope,
        role,
        expires_at: now + i64::from(req.expires_in_days) * MS_PER_DAY,
        created_by: caller.principal.subject.clone(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: scarab_identity::PrincipalTokenKind::Issued,
        operations,
        audience: None,
        oauth_client: None,
    };
    note_org(st, token.scope.org()).await?;
    store
        .put(&token, &token.stored_hash(&plaintext))
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    Ok((
        StatusCode::CREATED,
        Json(
            people::shown(
                st.identities.as_deref(),
                MintedTokenDto {
                    token: plaintext,
                    record: ApiTokenDto::from(token),
                },
            )
            .await,
        ),
    )
        .into_response())
}

/// The operation list a mint asked for, checked (ADR-0086 §6): `None` stays
/// `None` (no list). A list must name at least one operation, each an
/// ApiOperation of the route table that an API token can perform; it is
/// stored sorted, each id once.
fn token_operation_list(requested: Option<Vec<String>>) -> Result<Option<Vec<String>>, ApiError> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    if requested.is_empty() {
        return Err(ApiError::BadRequest(
            "`operations` must name at least one operation; leave it out for a token that may \
             use every operation its role allows"
                .into(),
        ));
    }
    let mut out: Vec<String> = Vec::with_capacity(requested.len());
    for id in requested {
        let Some(op) = step_up::ops::by_id(&id) else {
            return Err(ApiError::BadRequest(format!(
                "`operations` names `{id}`, which is not an operation"
            )));
        };
        if op.machine != step_up::ops::StepUpMachineUse::Requestable {
            return Err(ApiError::BadRequest(format!(
                "`operations` names `{id}`, which an API token can never perform"
            )));
        }
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out.sort();
    Ok(Some(out))
}

/// 32 bytes of CSPRNG, base64url without padding — a high-entropy bearer
/// secret, not a password, which is why the store hashes it with a plain digest
/// rather than stretching it.
fn random_token_secret() -> String {
    use base64::Engine as _;
    use rand::RngCore as _;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The order of the org's token list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenSort {
    /// Most recently used first; never-used tokens last.
    #[default]
    LastUsed,
    /// Most calls first.
    UseCount,
    /// Newest first.
    Created,
}

/// `GET /v1/orgs/{org}/tokens` query.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TokenListQuery {
    /// `last_used` (default), `use_count` or `created`; each descending, ties
    /// broken by newest first.
    #[serde(default)]
    pub sort: Option<TokenSort>,
}

/// Order `tokens` by `sort`, descending; ties go newest first, then by id, so
/// the order is stable.
fn sort_api_tokens(tokens: &mut [scarab_identity::ApiToken], sort: TokenSort) {
    use std::cmp::Reverse;
    tokens.sort_by(|a, b| {
        let primary = match sort {
            // `Option` orders `None` first, so reversed it puts never-used last.
            TokenSort::LastUsed => Reverse(a.last_used_at).cmp(&Reverse(b.last_used_at)),
            TokenSort::UseCount => b.use_count.cmp(&a.use_count),
            TokenSort::Created => std::cmp::Ordering::Equal,
        };
        primary
            .then(b.created_at.cmp(&a.created_at))
            .then(a.id.cmp(&b.id))
    });
}

/// List every token issued within this org, org- and project-scoped alike,
/// whoever holds it. Administer on the Org. Records only — there is no
/// plaintext to return.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/tokens",
    params(("org" = String, Path, description = "org"), TokenListQuery),
    summary = "List the API tokens issued in an org",
    responses(
        (status = 200, body = [ApiTokenDto]),
        (status = 400, description = "unknown `sort`"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "API tokens not configured")
    )
)]
async fn list_api_tokens(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(q): Query<TokenListQuery>,
) -> Result<Json<Vec<ApiTokenDto>>, ApiError> {
    let store = st.api_tokens.as_ref().ok_or(ApiError::NotFound)?;
    let scope = scarab_identity::Scope::Org(org.clone());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    // This process's unwritten calls first, so the counts read here include
    // them.
    flush_api_token_uses(&st).await;
    let mut tokens = store
        .list(&org)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    sort_api_tokens(&mut tokens, q.sort.unwrap_or_default());
    let dtos: Vec<ApiTokenDto> = tokens.into_iter().map(ApiTokenDto::from).collect();
    Ok(Json(people::shown(st.identities.as_deref(), dtos).await))
}

/// The tokens the caller holds, in every org, newest first. A token caller
/// sees only the ones inside its own scope.
#[utoipa::path(
    get,
    path = "/v1/me/tokens",
    summary = "List your own API tokens",
    responses(
        (status = 200, body = [ApiTokenDto]),
        (status = 401, description = "not signed in"),
        (status = 404, description = "API tokens not configured")
    )
)]
async fn list_own_api_tokens(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ApiTokenDto>>, ApiError> {
    let store = st.api_tokens.as_ref().ok_or(ApiError::NotFound)?;
    let caller = authenticate(&st, &headers, Action::Read).await?;
    flush_api_token_uses(&st).await;
    let tokens = store
        .list_owned(&caller.principal.subject)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let dtos: Vec<ApiTokenDto> = tokens
        .into_iter()
        .filter(|t| caller_sees_own_token(&caller, t))
        .map(ApiTokenDto::from)
        .collect();
    Ok(Json(people::shown(st.identities.as_deref(), dtos).await))
}

/// May `caller` see and revoke `token` through `/v1/me/tokens`? Only its
/// owner, and when the caller is itself a token, only one inside that
/// token's scope: a token for one project must not list its owner's tokens
/// in other orgs.
fn caller_sees_own_token(caller: &Caller, token: &scarab_identity::ApiToken) -> bool {
    token.owner_subject == caller.principal.subject
        && caller
            .grant
            .as_ref()
            .is_none_or(|grant| grant.covers(&token.scope))
}

/// Revoke one of the caller's own tokens — permanent, and effective on the
/// very next request that presents it. A signed-in person only: a token is
/// refused.
#[utoipa::path(
    delete,
    path = "/v1/me/tokens/{id}",
    params(("id" = String, Path, description = "token id - NOT the token itself")),
    summary = "Revoke one of your own API tokens",
    responses(
        (status = 204, description = "revoked"),
        (status = 403, description = "the caller is an API token"),
        (status = 404, description = "no such live token of yours")
    )
)]
async fn revoke_own_api_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let store = st.api_tokens.as_ref().ok_or(ApiError::NotFound)?;
    let caller = authenticate(&st, &headers, Action::Write).await?;
    // A token may not revoke tokens here. This route checks ownership and
    // nothing else, so a leaked read-only token could otherwise revoke every
    // other token its owner holds, admin ones included. The org route asks
    // for Administer on the org; a token that may do that can use it.
    if caller.grant.is_some() {
        return Err(ApiError::Forbidden);
    }
    // Someone else's token answers exactly as a missing one does, so the
    // route says nothing about which ids exist.
    let token = store
        .by_id(&id)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .filter(|t| caller_sees_own_token(&caller, t))
        .ok_or(ApiError::NotFound)?;
    let now = st.clock.now().await.0;
    match store
        .revoke(&token.id, now)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
    {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(ApiError::NotFound),
    }
}

/// Revoke an issued token — permanent, and effective on the very next request
/// that presents it. Administer on the Org.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/tokens/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "token id - NOT the token itself")
    ),
    summary = "Revoke an issued API token",
    responses(
        (status = 204, description = "revoked"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such live token in this org")
    )
)]
async fn revoke_api_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let store = st.api_tokens.as_ref().ok_or(ApiError::NotFound)?;
    let scope = scarab_identity::Scope::Org(org.clone());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    // Scoped by org BEFORE revoking: `id` alone is a global handle, and an
    // admin of one org must not be able to reach into another's by guessing.
    let tokens = store
        .list(&org)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    if !tokens.iter().any(|t| t.id == id) {
        return Err(ApiError::NotFound);
    }
    let now = st.clock.now().await.0;
    match store
        .revoke(&id, now)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
    {
        true => Ok(StatusCode::NO_CONTENT),
        // Already revoked. Reported rather than smoothed over, so the stamp of
        // when the credential actually died is never quietly rewritten.
        false => Err(ApiError::NotFound),
    }
}

/// How coarsely a token's `last_used_at` and call count are written back.
/// Observability, not accounting: the questions they answer are "is anyone
/// still using this?" and "which tokens carry the load?", and one write per
/// token per minute answers both without putting an UPDATE on the hot path of
/// every request a busy CI robot makes.
const API_TOKEN_TOUCH_INTERVAL_MS: i64 = 60_000;

/// Calls by API token that this process has counted and not yet written
/// (git-bug a4cb94f). Every authenticated token request adds one; the count
/// reaches the store in batches: when the token's `last_used_at` is a minute
/// old, when a token list is read, and from the server's one-minute flusher.
#[derive(Debug, Default)]
pub struct ApiTokenUses {
    /// token id → (calls not yet written, unix-ms of the latest of them).
    pending: std::sync::Mutex<std::collections::HashMap<String, (u64, i64)>>,
}

impl ApiTokenUses {
    fn record(&self, id: &str, now_ms: i64) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let entry = pending.entry(id.to_string()).or_insert((0, now_ms));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = entry.1.max(now_ms);
    }

    fn take(&self, id: &str) -> Option<(u64, i64)> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
    }

    fn drain(&self) -> Vec<(String, u64, i64)> {
        std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()))
            .into_iter()
            .map(|(id, (uses, last))| (id, uses, last))
            .collect()
    }
}

tokio::task_local! {
    /// Whether this request's API token use has been counted. Set by
    /// [`count_token_use_once`] around each routed request.
    static TOKEN_USE_COUNTED: std::cell::Cell<bool>;
}

/// Run one routed request so that its API token is counted once, however
/// many times it is authenticated. The step-up guard wraps every route in it.
pub(crate) async fn count_token_use_once<F: std::future::Future>(request: F) -> F::Output {
    TOKEN_USE_COUNTED
        .scope(std::cell::Cell::new(false), request)
        .await
}

/// Is this the first time the current request's token is counted? Outside
/// [`count_token_use_once`] every authentication counts.
fn first_token_use_of_request() -> bool {
    TOKEN_USE_COUNTED
        .try_with(|counted| !counted.replace(true))
        .unwrap_or(true)
}

/// Write every call this process has counted and not yet stored. Best-effort:
/// a failed write drops that batch, which only makes the count lower than it
/// should be. The server binary calls this every minute and at shutdown.
pub async fn flush_api_token_uses(st: &AppState) {
    let Some(store) = st.api_tokens.as_ref() else {
        return;
    };
    for (id, uses, last) in st.api_token_uses.drain() {
        let _ = store.touch(&id, last, uses).await;
    }
}

/// The authenticated caller of a request: who they are, plus — when the
/// credential was an issued API token — the narrowing that token carries.
///
/// This type exists because a token is **not** a principal. Building one and
/// handing it onward as a bare [`Principal`] would silently give the token
/// everything its owner has: every scoped decision in this file would resolve
/// the OWNER's bindings and never learn the caller was restricted to one repo.
/// Keeping the grant attached, and asking [`Caller::role_in`] rather than
/// `rbac.role_of` directly, is what makes the restriction real instead of
/// decorative.
#[derive(Debug, Clone)]
struct Caller {
    principal: Principal,
    /// `Some` when an issued API token authenticated this request.
    grant: Option<scarab_identity::ApiToken>,
    /// How the credential was presented. `None` only for the dev-insecure
    /// synthetic Owner (no session store wired), which presented nothing.
    via: Option<AuthVia>,
    /// The session behind the request, when it was one (cookie or Bearer) —
    /// what a StepUpConfirmation is bound to (ADR-0073 §4, §7).
    session: Option<SessionFacts>,
    /// The Plugin installation (its id) acting for this caller through
    /// PluginApi with a DelegatedCallerHandle (ADR-0086 §4). A delegated
    /// call never raises or satisfies a step-up.
    plugin_installation: Option<String>,
}

/// What ADR-0073 needs to know about the session a request rode on.
#[derive(Debug, Clone)]
struct SessionFacts {
    /// The session id itself — the bearer credential. Kept only so a
    /// StepUpConfirmationRequest raised over a Bearer session can seal it and
    /// re-check, at replay, that the session is still live. Never logged.
    id: step_up::requests::SessionSecret,
    /// Hex SHA-256 of the session id: confirmations are keyed by it, never
    /// by the id itself.
    id_hash: String,
    /// Until when it counts as a fresh browser login (first-passkey rule).
    fresh_login_until: Option<i64>,
}

impl Caller {
    /// A caller with no token narrowing and no session behind it — the
    /// dev-insecure synthetic Owner.
    fn dev_insecure_owner(principal: Principal) -> Self {
        Self {
            principal,
            grant: None,
            via: None,
            session: None,
            plugin_installation: None,
        }
    }

    /// May a window / action StepUpConfirmation stand for this caller? Only a
    /// human's own browser: a cookie session, never a token or a session
    /// presented as Bearer (ADR-0073 §7).
    fn is_browser_session(&self) -> bool {
        self.grant.is_none() && self.via == Some(AuthVia::Cookie) && self.session.is_some()
    }

    /// The `caller` column of an OrgSecurityEventLog row.
    fn event_label(&self) -> String {
        match (&self.grant, self.via) {
            (Some(token), _) => match &self.plugin_installation {
                Some(installation) => {
                    format!(
                        "api_token:{} via plugin_installation:{installation}",
                        token.id
                    )
                }
                None => format!("api_token:{}", token.id),
            },
            (None, Some(AuthVia::Cookie)) => "session:cookie".to_string(),
            (None, Some(AuthVia::Bearer)) => "session:bearer".to_string(),
            (None, None) => "dev:insecure".to_string(),
        }
    }

    /// This caller as [`StepUpService`](step_up::StepUpService) knows it.
    fn step_up_actor(&self) -> step_up::Actor {
        step_up::Actor {
            subject: self.principal.subject.clone(),
            display_name: self.principal.display_name.clone(),
            label: self.event_label(),
            session_hash: self.session.as_ref().map(|s| s.id_hash.clone()),
        }
    }

    /// May this caller act on an **untenanted** resource — one belonging to no
    /// Org or Project (an inline dev run, the catch-all default)?
    ///
    /// Never, for a token. A token's authority is a scope it covers, and an
    /// untenanted resource sits in no scope to be covered; answering anything
    /// else here would be a hole straight through the scoping the rest of this
    /// type enforces.
    fn may_globally(&self, action: Action) -> bool {
        self.grant.is_none() && self.principal.can(action)
    }

    /// The role this caller effectively holds in `scope`, token ceiling applied.
    async fn role_in(
        &self,
        st: &AppState,
        scope: &scarab_identity::Scope,
    ) -> Result<Option<scarab_identity::Role>, ApiError> {
        let live = live_role_in(st, &self.principal, scope).await?;
        match &self.grant {
            None => Ok(live),
            Some(token) if token.covers(scope) => Ok(token.effective_role(live)),
            Some(_) => Ok(None),
        }
    }

    /// How this caller's writes arrived (ADR-0086 §6): the PrincipalToken
    /// that authenticated it, or `None` for a session.
    fn delegation_trail(&self) -> Option<scarab_engine::DelegationTrail> {
        self.grant
            .as_ref()
            .map(|token| scarab_engine::DelegationTrail {
                token_id: token.id.clone(),
                token_kind: token.kind.as_str().to_string(),
                oauth_client: token.oauth_client.clone(),
                plugin_installation: self.plugin_installation.clone(),
            })
    }

    /// Refuse a token that carries an ApiOperation list (ADR-0086 §5, §6)
    /// on a request whose route's operation is not in it, or whose route
    /// names no operation at all: fail-closed, so a route the guard did not
    /// see can never widen a limited token. Any other caller passes.
    fn admit_route_operation(&self) -> Result<(), ApiError> {
        let Some(token) = &self.grant else {
            return Ok(());
        };
        let operation = step_up::guard::route_operation();
        if token.admits_operation(operation.map(|op| op.id)) {
            return Ok(());
        }
        let message = match operation {
            Some(op) => format!(
                "this API token may not use the operation `{}` ({}); it may use: {}",
                op.id,
                op.label,
                token.operations.as_deref().unwrap_or_default().join(", ")
            ),
            None => "this API token is limited to a list of operations, and this request \
                     matched no route that names one"
                .to_string(),
        };
        Err(ApiError::Ceremony {
            status: StatusCode::FORBIDDEN,
            code: "operation_not_granted",
            message,
        })
    }

    /// May this caller perform `action` in `scope`?
    async fn may(
        &self,
        st: &AppState,
        action: Action,
        scope: &scarab_identity::Scope,
    ) -> Result<bool, ApiError> {
        Ok(self
            .role_in(st, scope)
            .await?
            .is_some_and(|role| role.allows(action)))
    }
}

/// The role `principal` holds in `scope` **right now**, across the two live
/// sources ADR-0049 recognises: the C1 global bootstrap carried on the
/// principal, and the C2 native bindings in the store. The higher wins, exactly
/// as [`authorize_scoped`] has always treated them.
///
/// "Right now" is the load-bearing word for tokens. This is re-read on every
/// request rather than frozen into the token row at mint, which is why a
/// demotion reaches a token the instant it lands.
async fn live_role_in(
    st: &AppState,
    principal: &Principal,
    scope: &scarab_identity::Scope,
) -> Result<Option<scarab_identity::Role>, ApiError> {
    let global = principal.roles.iter().copied().max();
    let bound = match st.rbac.as_ref() {
        Some(rbac) => rbac
            .role_of(&principal.subject, scope)
            .await
            .map_err(|_| ApiError::Forbidden)?,
        None => None,
    };
    Ok(global.into_iter().chain(bound).max())
}

/// The global roles an issued token can re-derive for `subject` on **every**
/// request: the C1 bootstrap owners list, and nothing else.
///
/// Deliberately not `Principal::roles` off a session. Those are a login-time
/// snapshot — including the blanket `Viewer` login hands every human — and a
/// token capped by them would be capped by authority nothing can re-check
/// later, which is the frozen-authority trap this design exists to avoid. The
/// mint endpoint bounds a grant with exactly this view too, so what a minter is
/// allowed to issue and what the token will actually do cannot drift.
async fn token_owner_roles(st: &AppState, subject: &str) -> Vec<scarab_identity::Role> {
    // An owners entry naming an id since merged into this Principal still
    // means them (ADR-0069 §6). A store failure only ever costs authority.
    // An entry is typed as a handle and may be an id (ADR-0080 §4), so both
    // of each name count.
    let mut names = vec![subject.to_string()];
    if let Some(store) = st.identities.as_ref() {
        if let Ok(Some(p)) = store.principal(subject).await {
            names.push(p.handle);
        }
        for a in store.aliases_of(subject).await.unwrap_or_default() {
            names.push(a.id);
            names.push(a.handle);
        }
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    // The owners list is install-wide (ADR-0069), so any provider's view of it
    // answers; `max` keeps this correct should they ever differ.
    st.oauth_providers
        .iter()
        .filter_map(|o| o.bootstrap_owner_role(&names))
        .max()
        .into_iter()
        .collect()
}

/// Authenticate the request: resolve the credential (Bearer or cookie), enforce
/// expiry + the CSRF double-submit on cookie mutations, and return the
/// [`Caller`] — **no role decision** (that's [`authorize_scoped`]; `None` scope
/// for an untenanted resource).
/// With no session store configured, authn is **disabled** (dev/test) and every
/// caller is a synthetic Owner (the loud SCARAB_DEV_INSECURE posture).
async fn authenticate(
    st: &AppState,
    headers: &HeaderMap,
    action: Action,
) -> Result<Caller, ApiError> {
    // A StepUpConfirmationRequest being replayed (ADR-0073 §6): the request
    // carries no credential at all. The caller is rebuilt from what raised
    // it — the token by id, or the Bearer session — re-checked as live NOW
    // and narrowed to the human's live authority; headers are ignored, and
    // CSRF has nothing to defend (no browser sent this request). The
    // task-local is set only by the confirm endpoint around its replay.
    // A Plugin's call through PluginApi (ADR-0086 §4): the request carries
    // the installation's token and a DelegatedCallerHandle, which the
    // PluginApi middleware already checked. The caller is the handle's
    // PrincipalToken, narrowed to it; headers are ignored, as on a replay.
    // The task-local is set only by that middleware.
    if let Some(call) = plugin::api::delegated_call() {
        let caller = plugin::api::delegated_caller(st, &call).await?;
        caller.admit_route_operation()?;
        return Ok(caller);
    }
    if let Some(authority) = step_up::requests::replay_authority() {
        let caller = step_up::requests::replay_caller(st, &authority).await?;
        caller.admit_route_operation()?;
        return Ok(caller);
    }
    let Some(sessions) = st.sessions.as_ref() else {
        return Ok(Caller::dev_insecure_owner(Principal {
            subject: "anonymous".into(),
            handle: String::new(),
            display_name: None,
            roles: vec![scarab_identity::Role::Owner],
        }));
    };
    let (sid, via) = session_id(headers).ok_or(ApiError::Unauthorized)?;
    // Route on the prefix rather than probing both stores (ADR-0049
    // amendment): a mistyped token must fail as a token, with no chance of
    // being taken for a session id.
    if sid.starts_with(scarab_identity::API_TOKEN_PREFIX) {
        let caller = authenticate_api_token(st, &sid, via).await?;
        caller.admit_route_operation()?;
        return Ok(caller);
    }
    let session = sessions
        .get(&sid)
        .await
        .map_err(|_| ApiError::Unauthorized)?
        .ok_or(ApiError::Unauthorized)?;
    if !session.is_valid(st.clock.now().await.0) {
        return Err(ApiError::Unauthorized);
    }
    // CSRF (ADR-0049): a cookie-authenticated MUTATION must double-submit the
    // session's token in `x-csrf-token` — a cross-site form can make the
    // browser send the cookie, but it can never read the token. Bearer
    // requests (API/CLI) carry the credential explicitly; no CSRF surface.
    if action != Action::Read && via == AuthVia::Cookie {
        if !session.csrf_matches(presented_csrf(headers)) {
            return Err(ApiError::Forbidden);
        }
    }
    let facts = SessionFacts {
        id: step_up::requests::SessionSecret(session.id.clone()),
        id_hash: session_hash(&session.id),
        fresh_login_until: session.fresh_login_until(),
    };
    Ok(Caller {
        principal: session.principal,
        grant: None,
        via: Some(via),
        session: Some(facts),
        plugin_installation: None,
    })
}

/// The subprotocol the debug shell's WebSocket speaks. The server selects it,
/// never the CSRF entry, so the token is not echoed back.
pub const WS_PROTOCOL: &str = "scarab.v1";

/// The prefix of the `Sec-WebSocket-Protocol` entry that carries a browser's
/// CSRF token on a WebSocket handshake: `scarab.csrf.<token>`.
pub const WS_CSRF_PROTOCOL_PREFIX: &str = "scarab.csrf.";

/// The CSRF token a cookie request presents: the `x-csrf-token` header, or on
/// a WebSocket handshake, which cannot carry custom headers from a browser,
/// a `scarab.csrf.<token>` entry of `Sec-WebSocket-Protocol`. A cross-site
/// page can set neither: it cannot read the token, and a page sets the
/// subprotocol list only through the WebSocket API with values it knows.
fn presented_csrf(headers: &HeaderMap) -> Option<&str> {
    if let Some(v) = headers.get("x-csrf-token") {
        return v.to_str().ok();
    }
    let websocket = headers
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if !websocket {
        return None;
    }
    headers
        .get_all(axum::http::header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .find_map(|p| p.trim().strip_prefix(WS_CSRF_PROTOCOL_PREFIX))
}

/// Authenticate a `scarab_pat_…` bearer (ADR-0049 amendment): hash it, load the
/// row, check it is live, and build the [`Caller`] that its owner's identity
/// plus its own grant describe.
///
/// Every failure answers the same 401 on the wire — unknown, expired and
/// revoked are indistinguishable neighbours to a caller holding a bad string,
/// and telling them apart would turn this into an oracle for which tokens exist.
async fn authenticate_api_token(
    st: &AppState,
    plaintext: &str,
    via: AuthVia,
) -> Result<Caller, ApiError> {
    // A token is a Bearer credential, full stop. Honouring one from the cookie
    // jar would put it back on the ambient path CSRF exists to defend — and the
    // Bearer branch above is exempt from CSRF *precisely because* a Bearer
    // caller presents its credential deliberately.
    if via != AuthVia::Bearer {
        return Err(ApiError::Unauthorized);
    }
    let Some(store) = st.api_tokens.as_ref() else {
        return Err(ApiError::Unauthorized);
    };
    let token = store
        .by_hash(
            &scarab_identity::api_token_hash(plaintext),
            &scarab_identity::restricted_api_token_hash(plaintext),
        )
        .await
        .map_err(|_| ApiError::Unauthorized)?
        .ok_or(ApiError::Unauthorized)?;
    let now = st.clock.now().await.0;
    if !token.is_live(now) || !usable_on_core_routes(&token) {
        return Err(ApiError::Unauthorized);
    }
    // Observability, coarse and best-effort: a failure to record the use must
    // never fail the request that was being observed. Every request is
    // counted in memory, once even when it authenticates twice (the step-up
    // guard and then the handler); the batch is written once the stored last
    // use is a minute old (and by `flush_api_token_uses`).
    if first_token_use_of_request() {
        st.api_token_uses.record(&token.id, now);
        if token
            .last_used_at
            .is_none_or(|prev| now - prev >= API_TOKEN_TOUCH_INTERVAL_MS)
        {
            if let Some((uses, last)) = st.api_token_uses.take(&token.id) {
                let _ = store.touch(&token.id, last, uses).await;
            }
        }
    }
    let roles = token_owner_roles(st, &token.owner_subject).await;
    // The owner's handle: what a dispatch through the token records as its
    // Actor (ADR-0080 §4).
    let handle = st
        .people([token.owner_subject.as_str()])
        .await
        .handle(&token.owner_subject);
    Ok(Caller {
        principal: Principal {
            subject: token.owner_subject.clone(),
            handle,
            display_name: Some(format!("API token \u{201c}{}\u{201d}", token.name)),
            roles,
        },
        grant: Some(token),
        via: Some(via),
        session: None,
        plugin_installation: None,
    })
}

/// May `token` authenticate a request to the core API (ADR-0086 §6)? Only
/// an issued token with no audience. An `oauth` token is bound to the one
/// URL it was granted for and is never accepted on the core routes; an
/// issued token never carries an audience, so one that does is refused
/// rather than trusted.
pub(crate) fn usable_on_core_routes(token: &scarab_identity::PrincipalToken) -> bool {
    token.kind == scarab_identity::PrincipalTokenKind::Issued && token.audience.is_none()
}

/// Authorize `action` in `scope` (ADR-0049 C2). The decision is scope-aware:
/// a flat **global** role on the principal (the C1/owners bootstrap) allows
/// everywhere; otherwise the native role bindings decide **for the request's
/// Org/Project** — never a live forge call. `None` scope (an untenanted
/// resource) is global-only.
async fn authorize_scoped(
    st: &AppState,
    headers: &HeaderMap,
    action: Action,
    scope: Option<&scarab_identity::Scope>,
) -> Result<Principal, ApiError> {
    Ok(authorize_scoped_caller(st, headers, action, scope)
        .await?
        .principal)
}

/// [`authorize_scoped`], answering the whole [`Caller`]: what a write that
/// records how it arrived needs ([`Caller::delegation_trail`], ADR-0086 §6),
/// and what a decision that depends on the credential needs (a token never
/// approves a Gate by itself).
async fn authorize_scoped_caller(
    st: &AppState,
    headers: &HeaderMap,
    action: Action,
    scope: Option<&scarab_identity::Scope>,
) -> Result<Caller, ApiError> {
    let caller = authenticate(st, headers, action).await?;
    if caller.may_globally(action) {
        return Ok(caller);
    }
    if let Some(scope) = scope {
        if caller.may(st, action, scope).await? {
            return Ok(caller);
        }
    }
    Err(ApiError::Forbidden)
}

/// The tenant scope of a run (ADR-0049), if it was stamped at creation.
async fn run_scope(st: &AppState, run: &RunId) -> Option<scarab_identity::Scope> {
    st.db
        .run_tenant(run)
        .await
        .ok()
        .flatten()
        .map(|(org, name)| scarab_identity::Scope::Project { org, name })
}

/// How a request presented its session — Bearer carries the credential
/// explicitly (API/CLI); Cookie rides ambiently on browser requests and
/// therefore needs CSRF proof on mutations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthVia {
    Bearer,
    Cookie,
}

/// Extract a session id from `Authorization: Bearer <id>` or a
/// `scarab_session=<id>` cookie.
fn session_id(headers: &HeaderMap) -> Option<(String, AuthVia)> {
    if let Some(tok) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        return Some((tok.to_string(), AuthVia::Bearer));
    }
    cookie_value(headers, "scarab_session").map(|v| (v, AuthVia::Cookie))
}

/// The value of cookie `name`, if present.
fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let cookie = headers.get("cookie").and_then(|v| v.to_str().ok())?;
    cookie
        .split(';')
        .filter_map(|p| p.trim().strip_prefix(&format!("{name}=")))
        .map(str::to_string)
        .next()
}

/// The distinct principals who have approved a `manual` gate `step` in its
/// CURRENT wait, in approval order (ADR-0037) — approvals given before the
/// gate's latest re-arm (an expired wait that was retried) do not count. One
/// definition, shared with the engine's dedup: [`scarab_engine::gate_approvers`].
fn gate_approvers(events: &[EventKind], step: &StepId) -> Vec<String> {
    scarab_engine::gate_approvers(events, step)
}

/// [`gate_approvers`] of `run`'s gate `step`, each mapped to the id of the
/// Principal it names (ADR-0080 §3): an approval recorded under a handle
/// before the upgrade and one recorded under the id count as one person,
/// and both compare with an approver list of ids.
async fn current_gate_approvers(
    st: &AppState,
    run: &RunId,
    step: &StepId,
) -> Result<Vec<String>, ApiError> {
    let events = st.db.events(run).await.map_err(ApiError::Db)?;
    Ok(people::canonical_ids(st.identities.as_deref(), &gate_approvers(&events, step)).await)
}

/// `approvers` (ids) as the handles people read.
async fn approval_handles(st: &AppState, approvers: &[String]) -> Vec<String> {
    st.people(approvers.iter().map(String::as_str))
        .await
        .handles(approvers)
}

/// Whether `step` of `run`, a Run an Environment governs, is an Environment
/// approval gate (ADR-0078 §1), as Run creation marked it in the stored IR
/// ([`scarab_pipeline::StepSpec::counts_as_environment_approval_gate`]). A
/// Run whose stored IR cannot be read, or that has no such Step, counts as
/// one: fail-closed, the approvers are asked.
async fn is_environment_approval_gate(
    st: &AppState,
    run: &RunId,
    step: &StepId,
) -> Result<bool, ApiError> {
    let ir = st
        .db
        .run_ir(run)
        .await?
        .and_then(|ir| serde_json::from_value::<scarab_pipeline::PipelineIr>(ir).ok());
    Ok(ir
        .as_ref()
        .and_then(|ir| ir.steps.iter().find(|s| s.id == step.0))
        .is_none_or(|s| s.counts_as_environment_approval_gate()))
}

/// The answer to a gate approval.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateApprovalDto {
    /// The gate has released (now or before this approval).
    pub released: bool,
    /// The approvers recorded on the gate so far. Absent when the gate had
    /// already released.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approvals: Option<Vec<String>>,
    /// When the gate releases (epoch ms): the approvals are in and the
    /// Environment's wait timer is still running. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub releases_at: Option<i64>,
}

/// Approve a `manual` gate. The authenticated principal's
/// approval is recorded on the event log (append-only, idempotent).
///
/// An **Environment approval gate** (a Step after it uses the
/// Run's Environment's authority) releases only once the accumulated
/// approvals satisfy the Environment's effective rules for the run's Project
/// (`admits`) and its wait timer has run out on the gate's wait
/// clock. Approvals that complete the rules early are kept: the gate is
/// released by the scheduler when the timer runs out. On release the
/// deployment is written to the legacy history. Every other `manual` gate is
/// a plain gate: it releases on the first approval, with no step-up. An API
/// token never approves a gate by itself: its approval of any gate, a plain
/// one included, raises a StepUpConfirmationRequest its owner confirms. If the
/// Environment no longer exists or no longer admits the Project, no gate of
/// the Run releases (409). Authz'd as a write.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/gates/{step}/approve",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "the gate step's key (preferred) or its authored step id, percent-encoded")
    ),
    responses(
        (status = 202, body = GateApprovalDto, description = "approval recorded: the gate released, or it waits for more approvals or for its wait timer"),
        (status = 403, description = "the caller may not approve (insufficient role), a step-up is required (`step_up_required`, JSON), or a `gate.resolve` Policy refused the approval or holds the gate (plain text naming the Policy)"),
        (status = 404, description = "no such run or gate"),
        (status = 409, description = "not an approvable gate (not a manual gate, not pending, or not reached yet), or the run's Environment no longer exists or no longer admits its project")
    )
)]
async fn approve_gate(
    State(st): State<AppState>,
    Extension(guard): Extension<crate::step_up::GuardCtx>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, scope.as_ref()).await?;
    let principal = caller.principal.clone();
    let step = StepId(step);
    // ADR-0086 §6: a PrincipalToken never approves a `manual` Gate by
    // itself. An issued token (an API token) raises a
    // StepUpConfirmationRequest for every Gate, a plain one included, so its
    // owner confirms each approval. An `oauth` token (an app acting for its
    // owner) is refused with no request raised, so text an outsider wrote
    // into a log cannot send the owner a stream of confirmations. A session
    // decides as before.
    // Nor does a Plugin acting for its caller (ADR-0086 §4): PluginApi does
    // not serve this route, and this refuses a call that reaches it anyway.
    if caller.plugin_installation.is_some() {
        return Err(ApiError::Ceremony {
            status: StatusCode::FORBIDDEN,
            code: "token_never_approves",
            message: "a plugin acting for its caller never approves a gate".into(),
        });
    }
    let token_approval = match caller.grant.as_ref().map(|t| t.kind) {
        None => false,
        Some(scarab_identity::PrincipalTokenKind::Issued) => true,
        Some(scarab_identity::PrincipalTokenKind::Oauth) => {
            return Err(ApiError::Ceremony {
                status: StatusCode::FORBIDDEN,
                code: "token_never_approves",
                message: "a token granted to an app never approves a gate; approve it in a \
                          browser, or with an API token whose owner confirms the approval"
                    .into(),
            })
        }
    };

    // 0. The governing Environment's effective rules for this Project
    //    (ADR-0071 §3), resolved NOW — before the approval is recorded,
    //    because they decide whether recording it needs a step-up (ADR-0073
    //    §3): an approval on a gate of an Environment with approvers is a
    //    crown jewel. So is one whose Environment cannot be resolved (gone,
    //    no longer admitting the Project, or a store error) while governance
    //    is wired — fail-closed: the approval would count if it came back.
    //    A plain gate, or an Environment with no approvers, is exempt. The
    //    same snapshot then governs the release below, so the approval is
    //    judged and released under one set of rules.
    let ctx = st.db.run_deploy_context(&run).await.map_err(ApiError::Db)?;
    // ADR-0078 §1: only an Environment approval gate needs the approvers
    // and a step-up; a plain gate in the same Run releases on the first
    // approval.
    let approval_gate = ctx.is_some() && is_environment_approval_gate(&st, &run, &step).await?;
    // The approval stays recorded when the gate is held; it counts if the
    // Environment is restored.
    let governance = gate_release_governance(
        &st,
        ctx.as_ref(),
        "approval recorded, but the gate cannot release",
    )
    .await;
    match (&ctx, &governance) {
        (Some(c), Ok(Some(p))) if approval_gate && !p.approvers.is_empty() => {
            guard
                .require(
                    &st,
                    vec![format!(
                        "approves a deploy of `{}` into `{}`, which requires approvers",
                        c.project, c.environment
                    )],
                )
                .await?
        }
        (Some(c), Err(_)) if approval_gate => {
            guard
                .require(
                    &st,
                    vec![format!(
                        "approves a deploy of `{}` into `{}`, whose rules cannot be resolved",
                        c.project, c.environment
                    )],
                )
                .await?
        }
        _ if token_approval => {
            guard
                .require(
                    &st,
                    vec![format!(
                        "approves the gate `{}` with an API token; its owner confirms every \
                         approval a token makes",
                        step.0
                    )],
                )
                .await?
        }
        _ if !approval_gate => guard.exempt("not an Environment approval gate"),
        _ => guard.exempt("no approvers required"),
    }

    // ADR-0076 §6: a gate inlined from a yanked library version neither
    // takes an approval nor releases.
    refuse_yanked_step(&st, &run, &step, "the gate cannot release").await?;

    // 1. `gate.resolve` (ADR-0075 §2, ADR-0078 §6): one decision for this
    //    approval, made by the engine before the approval is recorded. The
    //    Environment's release rules are its built-in rule for an
    //    Environment approval gate, under the rules resolved at 0.; the
    //    org's and Project's `gate.resolve` Policies are evaluated next to
    //    it. A deny refuses the approval; an unmet requirement holds the
    //    gate.
    // A held gate (its Environment's rules cannot be resolved) still takes
    // the approval, and answers with the reason after recording it.
    let (protection, held) = match governance {
        Ok(p) => (p, None),
        Err(e) => (None, Some(e)),
    };
    // Approver lists and approvals compare as ids, whichever form each was
    // stored in (ADR-0080 §3).
    let protection = match protection {
        Some(p) => Some(people::canonical_protection(st.identities.as_deref(), &p).await),
        None => None,
    };
    let rules = match (&ctx, &protection) {
        (Some(c), Some(p)) if approval_gate => Some((c, p)),
        _ => None,
    };
    let checkpoint = if rules.is_some() || st.policies.is_some() {
        policy_checkpoints::GateResolveFacts::load(
            st.db.as_ref(),
            st.policies.as_deref(),
            &run,
            &step,
            ctx.as_ref(),
            approval_gate,
        )
        .await
        .map_err(ApiError::Db)?
        .filter(|f| rules.is_some() || f.has_policies())
    } else {
        None
    };
    let now = st.clock.now().await.0;
    // The gate's current wait: its open Attempt. When it began is what the
    // wait timer counts from (no open wait yet: count from now, which only
    // waits longer).
    let wait_began = st
        .db
        .steps_of_run(&run)
        .await
        .map_err(ApiError::Db)?
        .into_iter()
        .find(|s| s.step == step)
        .and_then(|s| {
            s.attempts
                .last()
                .filter(|a| a.outcome == scarab_engine::AttemptOutcome::Running)
                .map(|a| a.started_at.0)
        })
        .unwrap_or(now);
    let release_rule = |approvals: &[String]| {
        rules.map(|(c, p)| {
            scarab_policy::environment_rules::gate_release(
                scarab_policy::environment_rules::GateReleaseFacts {
                    git_ref: &c.git_ref,
                    protection: p,
                    approvals,
                    wait_began_ms: wait_began,
                    now_ms: now,
                },
            )
        })
    };
    let decide = |approvals: Vec<String>| {
        let release = release_rule(&approvals);
        let checkpoint = checkpoint.as_ref();
        let actor = policy_checkpoints::Named {
            id: principal.subject.clone(),
            handle: principal.handle().to_string(),
        };
        let st = &st;
        async move {
            let decision = match checkpoint {
                Some(f) => {
                    // A Policy reads handles, with the ids beside them.
                    let people = st.people(approvals.iter().map(String::as_str)).await;
                    let named: Vec<policy_checkpoints::Named> = approvals
                        .iter()
                        .map(|a| policy_checkpoints::Named {
                            id: a.clone(),
                            handle: people.handle(a),
                        })
                        .collect();
                    Some(
                        f.decide(
                            &actor,
                            &named,
                            now,
                            release.as_ref().map(|r| r.result.clone()),
                        )
                        .await
                        .map_err(ApiError::Db)?,
                    )
                }
                None => None,
            };
            Ok::<_, ApiError>((approvals, release, decision))
        }
    };
    let mut prospective = current_gate_approvers(&st, &run, &step).await?;
    if !prospective.contains(&principal.subject) {
        prospective.push(principal.subject.clone());
    }
    let mut decided = decide(prospective).await?;
    if let (Some(f), Some(decision)) = (&checkpoint, &decided.2) {
        if decision.is_denied() {
            let messages = decision.attributed_messages();
            f.record(st.policies.as_deref(), decision.clone(), now)
                .await
                .map_err(ApiError::Db)?;
            return Err(ApiError::Denied(format!(
                "the approval is refused: {}",
                messages.join("; ")
            )));
        }
    }

    // 2. Record this principal's approval — append-only, no resume, idempotent
    //    per (step, subject).
    match scarab_engine::record_gate_approval(
        st.db.as_ref(),
        st.clock.as_ref(),
        &run,
        &step,
        &principal.subject,
        caller.delegation_trail(),
    )
    .await
    {
        Ok(()) => {}
        Err(RerunError::StepNotFound(_)) => return Err(ApiError::NotFound),
        // The step exists but can't take an approval right now — not a manual
        // gate, or a gate that is no longer awaiting approval (skipped/terminal/
        // already released). 409, and NO phantom `GateApproved` was appended.
        Err(
            e @ (RerunError::DependencyNotSatisfied { .. }
            | RerunError::NotFailed { .. }
            | RerunError::NotAManualGate(_)
            | RerunError::GateNotPending { .. }
            | RerunError::GateNotReached { .. }
            | RerunError::NotARejectableGate(_)
            | RerunError::CreationUnfinished
            | RerunError::Replaced(_)
            | RerunError::WhenExcluded(_)),
        ) => return Err(ApiError::Conflict(e.to_string())),
        Err(RerunError::Db(e)) => return Err(ApiError::Db(e)),
    }

    // If the gate is already released, this is a late/duplicate approval — the
    // deploy already happened; nothing more to do (avoids double history).
    let released_already = st
        .db
        .steps_of_run(&run)
        .await
        .map_err(ApiError::Db)?
        .iter()
        .any(|s| s.step == step && s.status == StepStatus::Succeeded);
    if released_already {
        return Ok((
            StatusCode::ACCEPTED,
            Json(GateApprovalDto {
                released: true,
                approvals: None,
                releases_at: None,
            }),
        )
            .into_response());
    }

    // 3. The accumulated approvers, as recorded; the governing Environment's
    //    rules were resolved at 0., NOW rather than at Run creation: an
    //    admin's change since — tightened rules, a withdrawn eligibility, a
    //    deleted Environment — governs the release. Another approval recorded
    //    since the decision was made changes the approvals: decide again.
    let approvers = current_gate_approvers(&st, &run, &step).await?;
    if let Some(e) = held {
        return Err(e);
    }
    if approvers != decided.0 {
        decided = decide(approvers).await?;
    }
    let (approvers, release, decision) = decided;
    if let (Some(f), Some(decision)) = (&checkpoint, decision) {
        // A deny is enforced here as at 1.: a decision made again over
        // approvals recorded since can deny where the first allowed (a
        // Policy over who approved). The approval stays recorded, as on a
        // held gate; the gate does not release.
        let denied = decision.is_denied().then(|| decision.attributed_messages());
        f.record(st.policies.as_deref(), decision, now)
            .await
            .map_err(ApiError::Db)?;
        if let Some(messages) = denied {
            return Err(ApiError::Denied(format!(
                "approval recorded, but the gate does not release: {}",
                messages.join("; ")
            )));
        }
    }

    // 4. An Environment approval gate releases only when the release rule
    //    passes: the required approvals are in, the ref is still allowed,
    //    and the wait timer has run out. A plain gate releases now.
    if let Some(release) = release {
        let Some(met) = release.met else {
            return Ok((
                StatusCode::ACCEPTED,
                Json(GateApprovalDto {
                    released: false,
                    approvals: Some(approval_handles(&st, &approvers).await),
                    releases_at: None,
                }),
            )
                .into_response());
        };
        // ADR-0078 §4: the approvals are in. Record them with the approver
        // set they met (what each launch behind the gate checks again) and
        // when the wait timer, counted on the gate's wait clock, runs out.
        let recorded = scarab_engine::environment_approval_met(
            &st.db.events(&run).await.map_err(ApiError::Db)?,
            &step,
        );
        let recorded = match recorded {
            Some(r) => Some((
                people::canonical_approver_set(st.identities.as_deref(), &r.approvers).await,
                r.required,
                r.release_at,
            )),
            None => None,
        };
        if recorded
            .as_ref()
            .map(|(approvers, required, release_at)| (approvers, *required, *release_at))
            != Some((&met.approvers, met.required, met.release_at))
        {
            st.db
                .append_event(&EventKind {
                    version: EVENT_VERSION,
                    run: run.clone(),
                    kind: EventPayload::EnvironmentApprovalMet {
                        step: step.clone(),
                        approvers: met.approvers,
                        required: met.required,
                        release_at: met.release_at,
                    },
                    at: Timestamp(now),
                })
                .await
                .map_err(ApiError::Db)?;
        }
        if release.result.outcome != scarab_policy::decision::PolicyOutcome::Passed {
            // The scheduler releases the gate when the timer runs out.
            return Ok((
                StatusCode::ACCEPTED,
                Json(GateApprovalDto {
                    released: false,
                    approvals: Some(approval_handles(&st, &approvers).await),
                    releases_at: Some(met.release_at),
                }),
            )
                .into_response());
        }
    }

    // 5. Finalize the gate and resume the run (exactly-once).
    match scarab_engine::release_gate(st.db.as_ref(), st.clock.as_ref(), &run, &step).await {
        Ok(()) => {}
        Err(RerunError::StepNotFound(_)) => return Err(ApiError::NotFound),
        Err(
            e @ (RerunError::DependencyNotSatisfied { .. }
            | RerunError::NotFailed { .. }
            | RerunError::NotAManualGate(_)
            | RerunError::GateNotPending { .. }
            | RerunError::GateNotReached { .. }
            | RerunError::NotARejectableGate(_)
            | RerunError::CreationUnfinished
            | RerunError::Replaced(_)
            | RerunError::WhenExcluded(_)),
        ) => return Err(ApiError::Conflict(e.to_string())),
        Err(RerunError::Db(e)) => return Err(ApiError::Db(e)),
    }

    // Derive `released` from the real post-release state rather than assuming:
    // `release_gate` swallows a non-Pending CAS as an exactly-once no-op, so a
    // bare `Ok(())` does not by itself prove a transition. The gate is released
    // iff its step is now `Succeeded`.
    let released = st
        .db
        .steps_of_run(&run)
        .await
        .map_err(ApiError::Db)?
        .iter()
        .any(|s| s.step == step && s.status == StepStatus::Succeeded);

    Ok((
        StatusCode::ACCEPTED,
        Json(GateApprovalDto {
            released,
            approvals: Some(approvers),
            releases_at: None,
        }),
    )
        .into_response())
}

/// `POST /v1/runs/{id}/gates/{step}/reject` body: why the gate is failed.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RejectGateRequest {
    /// The human reason, journalled on the gate's verdict and its Attempt.
    /// Required: 1 to 1024 bytes once trimmed.
    pub reason: String,
}

/// The longest gate-reject reason accepted, in bytes (after trimming).
const GATE_REJECT_REASON_MAX_BYTES: usize = 1024;

/// A reject reason, trimmed and bounded (1..=1024 bytes), or a 400. A NUL
/// is refused too: Postgres cannot store it, so it would fail the write.
fn gate_reject_reason(reason: &str) -> Result<&str, ApiError> {
    let reason = reason.trim();
    if reason.is_empty() || reason.len() > GATE_REJECT_REASON_MAX_BYTES {
        return Err(ApiError::BadRequest(format!(
            "reason is required: 1 to {GATE_REJECT_REASON_MAX_BYTES} bytes"
        )));
    }
    if reason.contains('\0') {
        return Err(ApiError::BadRequest(
            "reason contains a NUL character".into(),
        ));
    }
    Ok(reason)
}

/// Reject a waiting gate: fail it with a reason.
///
/// For any gate — `manual`, `timer` or `external` — that is pending and
/// reached (every step it needs has succeeded; slice b, criteria 2 and 3).
/// The gate's Attempt fails with
/// the reason and the rejecting principal, its dependents are skipped, and the
/// run ends `failed`; retrying the gate opens a new wait that asks again.
///
/// Authz'd as a run write, the same as approve. A reject only ever stops a
/// deploy — any writer can already cancel the run — so it does NOT consult the
/// Environment's approver rules, and it works when the Environment is gone or
/// no longer admits the project: the clean way out of a held gate.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/gates/{step}/reject",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "the gate step's key (preferred) or its authored step id, percent-encoded")
    ),
    request_body = RejectGateRequest,
    responses(
        (status = 202, description = "this call rejected the gate: `{\"rejected\": true}`"),
        (status = 400, description = "missing, empty or over-long reason"),
        (status = 404, description = "no such run or step"),
        (status = 409, description = "not a rejectable gate, not pending, or not reached yet")
    )
)]
async fn reject_gate(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
    body: Bytes,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, scope.as_ref()).await?;
    let req: RejectGateRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("bad reject body: {e}")))?;
    let reason = gate_reject_reason(&req.reason)?;
    gate_reject_outcome(
        scarab_engine::reject_gate(
            st.db.as_ref(),
            st.clock.as_ref(),
            &run,
            &StepId(step),
            &caller.principal.subject,
            reason,
            caller.delegation_trail(),
        )
        .await,
    )?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "rejected": true })),
    )
        .into_response())
}

/// Map a [`scarab_engine::reject_gate`] outcome: `Ok(false)` (a racing
/// resolver got there first) is a 409 like any other not-pending gate.
fn gate_reject_outcome(res: Result<bool, RerunError>) -> Result<(), ApiError> {
    match rerun_outcome(res)? {
        true => Ok(()),
        false => Err(ApiError::Conflict(
            "the gate is no longer awaiting a verdict".into(),
        )),
    }
}

/// The governing Environment's effective rules for releasing a Deploy Run's
/// gate, resolved NOW (ADR-0071 §2-3) — shared by every path that releases a
/// gate by request (`approve_gate`, `release_gate_external`) so neither can
/// drift into "no rules, release".
///
/// Fail-closed: a gate is the last point before the deploy proceeds, so an
/// Environment that no longer exists, or no longer admits this Project, holds
/// it with a 409 whose message starts with `held`. `Ok(None)` = a plain gate
/// (no deploy context) or a hand-built state with no governance store, which
/// releases as it always did.
///
/// Timer gates release inside the engine with no request to hold; the engine
/// asks [`Executor::gate_refusal`](scarab_engine::ports::Executor::gate_refusal)
/// first, and `SecretInjectingExecutor` answers it with the same Environment
/// check, so the gate fails with the reason.
async fn gate_release_governance(
    st: &AppState,
    ctx: Option<&scarab_engine::DeployContext>,
    held: &str,
) -> Result<Option<scarab_project::EffectiveProtection>, ApiError> {
    let (Some(c), Some(store)) = (ctx, st.environment_governance.as_ref()) else {
        return Ok(None);
    };
    let governance = store
        .deploy_governance(&c.org, &c.project, &c.environment)
        .await
        .map_err(org_environments::org_environment_api_error)?;
    match governance {
        None => Err(ApiError::Conflict(format!(
            "{held}: {}",
            unknown_environment_message(&c.org, &c.project, &c.environment)
        ))),
        Some(g) if !g.eligible => Err(ApiError::Conflict(format!(
            "{held}: {}",
            not_eligible_message(&c.org, &c.project, &c.environment)
        ))),
        Some(g) => Ok(Some(g.effective_protection())),
    }
}

/// HTTP header carrying an external-gate release token (`sha256=<hex>`).
const GATE_TOKEN_HEADER: &str = "x-scarab-gate-token";

/// Optional `POST /v1/runs/{id}/gates/{step}/release` body: an external gate's
/// verdict. Absent (or `passed: true`) releases the gate; `passed: false`
/// fails it with `reason`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ExternalGateVerdict {
    /// `false` fails the gate; `true` (the default) releases it.
    #[serde(default = "default_true")]
    pub passed: bool,
    /// Why the gate failed — required (1 to 1024 bytes, trimmed) with
    /// `passed: false`; ignored on a release.
    #[serde(default)]
    pub reason: Option<String>,
}

impl Default for ExternalGateVerdict {
    fn default() -> Self {
        Self {
            passed: true,
            reason: None,
        }
    }
}

/// Release an **external** gate by presenting its token — the path an
/// outside system (a deploy webhook, a change-management tool) uses instead of an
/// interactive approval. The token is `HMAC-SHA256(secret, "{run}:{step}")`
/// (`sha256=<hex>`), verified in constant time; no per-gate storage. The endpoint
/// is 404 when no token secret is configured, and only releases gates of kind
/// `external` (manual gates stay approval-only). In a Deploy Run, the gate is
/// held (409) when the run's Environment no longer exists or no longer admits
/// its Project — the same check `approve_gate` makes. The token
/// proves who is releasing, not that the deploy is still allowed.
///
/// The same token can instead **fail** the gate with a reason: a body of
/// `{"passed": false, "reason": "…"}` rejects it (journalled `by
/// external:{step}`). A fail is never held — it only stops the deploy — so it
/// skips the Environment check. No body, or `"passed": true`, is a release.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/gates/{step}/release",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "the gate step's key (preferred) or its authored step id, percent-encoded")
    ),
    request_body(content = Option<ExternalGateVerdict>, description = "external gate (`x-scarab-gate-token`): optional, `{\"passed\": false, \"reason\": \"…\"}` fails the gate instead of releasing it. Plugin gate (a plugin's `scarab-api` bearer token): a `PluginGateRelease`, `{\"attempt\", \"passed\": true, \"outputs\": {…}}` or `{\"attempt\", \"passed\": false, \"reason\": \"…\"}`"),
    responses(
        (status = 202, description = "gate released (or, with a fail body, failed)"),
        (status = 400, description = "malformed body, or a fail without a 1..1024-byte reason"),
        (status = 401, description = "bad or missing token"),
        (status = 404, description = "no such external gate, or token release disabled"),
        (status = 409, description = "the gate is not pending or not reached yet, or (a release) the run's Environment no longer exists or no longer admits its project")
    )
)]
async fn release_gate_external(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    // A plugin answering one of its own gates (ADR-0076 §7) presents its
    // `scarab-api` token, never a gate token.
    if plugin::gates::is_plugin_call(&headers) {
        return plugin::gates::release(&st, &headers, &id, &step, &body).await;
    }
    // Token release is opt-in: without a configured secret the endpoint 404s.
    let Some(secret) = st.gate_token_secret.as_ref() else {
        return Err(ApiError::NotFound);
    };
    let run = RunId(id);
    let step = StepId(step);

    // Only external gates are token-releasable; manual/timer are not.
    let is_external = st
        .db
        .steps_of_run(&run)
        .await?
        .iter()
        .any(|s| s.step == step && s.gate_kind.as_deref() == Some("external"));
    if !is_external {
        return Err(ApiError::NotFound);
    }

    // Verify the token = HMAC(secret, "{run}:{step}"), constant-time.
    let message = format!("{}:{}", run.0, step.0);
    let token = headers.get(GATE_TOKEN_HEADER).and_then(|v| v.to_str().ok());
    scarab_forge_github::verify_signature(secret, message.as_bytes(), token)
        .map_err(|_| ApiError::Unauthorized)?;

    // A fail verdict (only read once the token verifies): reject with the
    // reason. Never held by the Environment — it only stops the deploy.
    let verdict: ExternalGateVerdict = if body.iter().all(u8::is_ascii_whitespace) {
        ExternalGateVerdict::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::BadRequest(format!("bad gate verdict body: {e}")))?
    };
    if !verdict.passed {
        let reason = gate_reject_reason(verdict.reason.as_deref().unwrap_or_default())?;
        gate_reject_outcome(
            scarab_engine::reject_gate(
                st.db.as_ref(),
                st.clock.as_ref(),
                &run,
                &step,
                &format!("external:{}", step.0),
                reason,
                None,
            )
            .await,
        )?;
        return Ok(StatusCode::ACCEPTED);
    }

    // Only after the token verifies: an unauthenticated caller learns nothing
    // about the Environment. The rules themselves are not evaluated — the
    // token IS this gate's approval (ADR-0034) — only whether the deploy may
    // still proceed at all.
    let ctx = st.db.run_deploy_context(&run).await?;
    gate_release_governance(&st, ctx.as_ref(), "the gate cannot release").await?;
    // ADR-0076 §6: nor does one inlined from a yanked library version.
    refuse_yanked_step(&st, &run, &step, "the gate cannot release").await?;

    match scarab_engine::release_gate(st.db.as_ref(), st.clock.as_ref(), &run, &step).await {
        Ok(()) => Ok(StatusCode::ACCEPTED),
        Err(RerunError::StepNotFound(_)) => Err(ApiError::NotFound),
        Err(
            e @ (RerunError::DependencyNotSatisfied { .. }
            | RerunError::NotFailed { .. }
            | RerunError::NotAManualGate(_)
            | RerunError::GateNotPending { .. }
            | RerunError::GateNotReached { .. }
            | RerunError::NotARejectableGate(_)
            | RerunError::CreationUnfinished
            | RerunError::Replaced(_)
            | RerunError::WhenExcluded(_)),
        ) => Err(ApiError::Conflict(e.to_string())),
        Err(RerunError::Db(e)) => Err(ApiError::Db(e)),
    }
}

/// 409 when `step` of `run` was inlined from a library version yanked in
/// the run's org (ADR-0076 §6), naming the version and the reason after
/// `refused` (what does not happen: "the gate cannot release").
async fn refuse_yanked_step(
    st: &AppState,
    run: &RunId,
    step: &StepId,
    refused: &str,
) -> Result<(), ApiError> {
    match libraries::stored_step_yank_refusal(st.db.as_ref(), st.libraries.as_deref(), run, &step.0)
        .await
    {
        Ok(None) => Ok(()),
        Ok(Some(refusal)) => Err(ApiError::Conflict(format!("{refused}: {refusal}"))),
        Err(e) => Err(ApiError::Db(DbError::Other(e))),
    }
}

/// HTTP header carrying the fence-scoped step-results ingest token (`sha256=<hex>`).
const RESULTS_TOKEN_HEADER: &str = "x-scarab-results-token";
/// HTTP header carrying the attempt id the token is scoped to.
const RESULTS_ATTEMPT_HEADER: &str = "x-scarab-attempt";
/// Cap on an ingested results body — results are small consumable values
/// (ADR-0041), not blobs.
const RESULTS_MAX_BYTES: usize = 64 * 1024;

/// The message an ADR-0042 results token signs: the `{run}:{step}:{attempt}`
/// fence. The k8s executor mints `HMAC-SHA256(secret, this)`; this endpoint
/// verifies it. Kept as one function so both sides format the fence identically.
pub fn results_token_message(run: &str, step: &str, attempt: &str) -> String {
    format!("{run}:{step}:{attempt}")
}

/// Ingest a step's named results: the trusted per-Pod egress
/// sidecar POSTs `{ name: value, … }` here, authenticated by a fence-scoped
/// token, and the control plane persists them to `step_runs.results`. The
/// untrusted step never calls this — only the sidecar holds the token.
///
/// 404 when no token secret is configured; 401 on a bad/missing token; 404 for
/// an unknown step; 413 for an over-large body; 409 when the attempt is no
/// longer the step's running frontier. The write is idempotent on the fence
/// (a re-drive overwrites deterministically).
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/steps/{step}/results",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded")
    ),
    responses(
        (status = 202, description = "results recorded"),
        (status = 401, description = "bad or missing token"),
        (status = 404, description = "no such step, or results ingest disabled"),
        (status = 409, description = "the attempt is not the step's running frontier")
    )
)]
async fn ingest_step_results(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::step_path::RunStep { run: id, step }: crate::step_path::RunStep,
    Json(results): Json<std::collections::BTreeMap<String, serde_json::Value>>,
) -> Result<StatusCode, ApiError> {
    // A Step's results are its own output: a NUL in one is replaced, not
    // refused, so the rest of its results still arrive.
    let results = replace_nul_in_results(results);
    // Ingest is opt-in: without a configured secret the endpoint 404s.
    let Some(secret) = st.results_token_secret.as_ref() else {
        return Err(ApiError::NotFound);
    };
    let run = RunId(id);
    let step = StepId(step);

    // Verify the fence-scoped token = HMAC(secret, "{run}:{step}:{attempt}").
    let attempt = headers
        .get(RESULTS_ATTEMPT_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("0");
    let message = results_token_message(&run.0, &step.0, attempt);
    let token = headers
        .get(RESULTS_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok());
    scarab_forge_github::verify_signature(secret, message.as_bytes(), token)
        .map_err(|_| ApiError::Unauthorized)?;

    // Bound the payload — results are small values, not blobs.
    let encoded = serde_json::to_vec(&results).unwrap_or_default();
    if encoded.len() > RESULTS_MAX_BYTES {
        return Err(ApiError::BadRequest(format!(
            "results exceed {RESULTS_MAX_BYTES} bytes"
        )));
    }

    // The token authenticates the fence; still require the step to exist so a
    // stray token can't create phantom rows.
    let exists = st
        .db
        .steps_of_run(&run)
        .await?
        .iter()
        .any(|s| s.step == step);
    if !exists {
        return Err(ApiError::NotFound);
    }

    // The fence the token authenticated names the attempt — the ingested
    // results land on that attempt's immutable evidence row as well as the
    // step's latest-evidence denormalization (ADR-0056) — but only while that
    // attempt is the step's frontier and the step still runs (review safety
    // S1). A late POST after the verdict was released (the bounded drain,
    // git-bug f02588d), or from a superseded attempt, would overwrite results
    // dependents already consumed: 409, nothing written.
    match st
        .db
        .ingest_attempt_results(&run, &step, &AttemptId(attempt.to_string()), &results)
        .await
    {
        Ok(()) => Ok(StatusCode::ACCEPTED),
        Err(DbError::Conflict) => Err(ApiError::Conflict(format!(
            "attempt `{attempt}` of step `{}` is no longer running: its results were \
             already settled",
            step.0
        ))),
        Err(e) => Err(e.into()),
    }
}

/// `results` with every NUL (U+0000), in a name or anywhere in a value,
/// replaced by U+FFFD. Postgres `jsonb` cannot hold U+0000, so a result
/// carrying one failed the write with a 500 (git-bug 10584e2); U+FFFD shows the
/// reader where the text was changed.
fn replace_nul_in_results(
    results: std::collections::BTreeMap<String, serde_json::Value>,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    fn text(s: String) -> String {
        if s.contains('\0') {
            s.replace('\0', "\u{FFFD}")
        } else {
            s
        }
    }
    fn value(v: serde_json::Value) -> serde_json::Value {
        use serde_json::Value;
        match v {
            Value::String(s) => Value::String(text(s)),
            Value::Array(items) => Value::Array(items.into_iter().map(value).collect()),
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .map(|(k, v)| (text(k), value(v)))
                    .collect(),
            ),
            other => other,
        }
    }
    results
        .into_iter()
        .map(|(k, v)| (text(k), value(v)))
        .collect()
}

/// A 400 when a dispatch `reason` holds a NUL (U+0000): Postgres cannot store
/// it as the Run's Headline, so it failed the write with a 500 (git-bug
/// 10584e2).
fn refuse_nul_reason(reason: Option<&str>) -> Result<(), ApiError> {
    if reason.is_some_and(|r| r.contains('\0')) {
        return Err(ApiError::BadRequest(
            "reason contains a NUL character".into(),
        ));
    }
    Ok(())
}

/// Build a [`SecretScope`] from the flat org/repo/environment selector
/// (ADR-0014, 0024): an environment with a repo is that repo's value for
/// the Environment, an environment alone is the org's value for it.
/// The RBAC scope of an (org, optional repo) coordinate (ADR-0049): a repo
/// pins the Project; bare org is Org scope. Environment adds no RBAC scope —
/// deploy authorization is the protection rules (ADR-0037).
fn rbac_scope(org: &str, repo: Option<&str>) -> scarab_identity::Scope {
    match repo {
        Some(name) => scarab_identity::Scope::Project {
            org: org.to_string(),
            name: name.to_string(),
        },
        None => scarab_identity::Scope::Org(org.to_string()),
    }
}

fn secret_scope(
    org: String,
    repo: Option<String>,
    environment: Option<String>,
) -> Result<scarab_secrets::SecretScope, ApiError> {
    if org.is_empty() {
        return Err(ApiError::BadRequest("org is required".into()));
    }
    // An empty name is no Environment: refused rather than read as one.
    if environment.as_deref() == Some("") {
        return Err(ApiError::BadRequest("environment must not be empty".into()));
    }
    match (repo, environment) {
        (None, None) => Ok(scarab_secrets::SecretScope::Org { org }),
        (Some(repo), None) => Ok(scarab_secrets::SecretScope::Repo { org, repo }),
        (Some(repo), Some(environment)) => Ok(scarab_secrets::SecretScope::EnvironmentProject {
            org,
            project: repo,
            environment,
        }),
        (None, Some(environment)) => {
            Ok(scarab_secrets::SecretScope::OrgEnvironment { org, environment })
        }
    }
}

/// The `(org, Environment)` a secret scope belongs to, for the two scopes
/// that live only while their Environment does.
fn scope_environment(scope: &scarab_secrets::SecretScope) -> Option<(&str, &str)> {
    match scope {
        scarab_secrets::SecretScope::EnvironmentProject {
            org, environment, ..
        }
        | scarab_secrets::SecretScope::OrgEnvironment { org, environment } => {
            Some((org.as_str(), environment.as_str()))
        }
        scarab_secrets::SecretScope::Org { .. } | scarab_secrets::SecretScope::Repo { .. } => None,
    }
}

pub(crate) fn secret_err(e: scarab_secrets::SecretError) -> ApiError {
    use scarab_secrets::SecretError;
    match e {
        SecretError::NotFound => ApiError::NotFound,
        SecretError::Denied => ApiError::Forbidden,
        SecretError::Backend(m) => ApiError::Db(DbError::Other(m)),
    }
}

/// Define (or overwrite) a secret at a scope. The value is stored
/// envelope-encrypted and is **never** returned by any endpoint. Administering
/// secrets requires the Administer capability.
#[utoipa::path(
    post,
    path = "/v1/secrets",
    request_body = PutSecretRequest,
    responses(
        (status = 204, description = "secret stored"),
        (status = 404, description = "secrets not configured"),
        (status = 409, description = "an Environment-scoped secret whose Environment does not exist")
    )
)]
async fn put_secret(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<PutSecretRequest>,
) -> Result<StatusCode, ApiError> {
    let scope = rbac_scope(&req.org, req.repo.as_deref());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    refuse_reserved_secret_org(&req.org)?;
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;
    if req.name.is_empty() {
        return Err(ApiError::BadRequest("name is required".into()));
    }
    note_org(&st, &req.org).await?;
    let scope = secret_scope(req.org, req.repo, req.environment)?;
    // An Environment secret lives only while its Environment does (git-bug
    // 52964b4): no secret under a name with no Environment, which also
    // keeps a write out of a Duplicate's target until the Duplicate has
    // created it. Deleting the Environment is refused while it holds any.
    // The check and the write hold the Environment name's claim, which a
    // delete takes too, so the two cannot interleave (git-bug 1a81c63). It
    // is released before the answer.
    let claim = match (
        scope_environment(&scope),
        st.environment_governance.as_deref(),
    ) {
        (Some((org, environment)), Some(governance)) => Some(
            governance
                .claim_environment_name(org, environment)
                .await
                .map_err(org_environments::org_environment_api_error)?
                .ok_or_else(|| {
                    ApiError::Conflict(format!(
                        "environment `{environment}` is being changed (created, duplicated or \
                         deleted); try again"
                    ))
                })?,
        ),
        _ => None,
    };
    let written = async {
        if let (Some((org, environment)), Some(envs)) =
            (scope_environment(&scope), st.org_environments.as_ref())
        {
            let exists = envs
                .get_org_environment(org, environment)
                .await
                .map_err(org_environments::org_environment_api_error)?
                .is_some();
            if !exists {
                return Err(ApiError::Conflict(format!(
                    "environment `{environment}` does not exist in `{org}`: create it before \
                     setting its secrets"
                )));
            }
        }
        secrets
            .put(
                &scope,
                scarab_secrets::Secret {
                    key: req.name,
                    value: req.value.into_bytes(),
                },
            )
            .await
            .map_err(secret_err)
    }
    .await;
    org_environments::release_claim(claim).await;
    written?;
    Ok(StatusCode::NO_CONTENT)
}

/// List the secret **names** at a scope — never the values.
#[utoipa::path(
    get,
    path = "/v1/secrets",
    params(
        ("org" = String, Query, description = "owning org"),
        ("repo" = Option<String>, Query, description = "repo (repo/env scope)"),
        ("environment" = Option<String>, Query, description = "environment (env scope)")
    ),
    responses(
        (status = 200, body = SecretListResponse),
        (status = 404, description = "secrets not configured")
    )
)]
async fn list_secrets(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<SecretScopeQuery>,
) -> Result<Json<SecretListResponse>, ApiError> {
    let rscope = rbac_scope(&q.org, q.repo.as_deref());
    authorize_scoped(&st, &headers, Action::Administer, Some(&rscope)).await?;
    refuse_reserved_secret_org(&q.org)?;
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;
    let scope = secret_scope(q.org, q.repo, q.environment)?;
    let names = secrets.list_scoped(&scope).await.map_err(secret_err)?;
    Ok(Json(SecretListResponse { names }))
}

/// Delete a secret at a scope. Idempotent.
#[utoipa::path(
    delete,
    path = "/v1/secrets",
    params(
        ("org" = String, Query, description = "owning org"),
        ("repo" = Option<String>, Query, description = "repo (repo/env scope)"),
        ("environment" = Option<String>, Query, description = "environment (env scope)"),
        ("name" = String, Query, description = "secret name to delete")
    ),
    responses(
        (status = 204, description = "deleted (idempotent)"),
        (status = 404, description = "secrets not configured")
    )
)]
async fn delete_secret(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<SecretScopeQuery>,
) -> Result<StatusCode, ApiError> {
    let rscope = rbac_scope(&q.org, q.repo.as_deref());
    authorize_scoped(&st, &headers, Action::Administer, Some(&rscope)).await?;
    refuse_reserved_secret_org(&q.org)?;
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;
    let name = q
        .name
        .clone()
        .filter(|n| !n.is_empty())
        .ok_or_else(|| ApiError::BadRequest("name is required".into()))?;
    let scope = secret_scope(q.org, q.repo, q.environment)?;
    secrets.delete(&scope, &name).await.map_err(secret_err)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Where the retired per-repo environment writes went (ADR-0071 §10). Said in
/// the 410 body, so a script still calling them learns the replacement from
/// the failure itself.
fn per_repo_environment_writes_gone(org: &str, repo: &str, name: &str) -> ApiError {
    ApiError::Gone(format!(
        "per-repo environments were replaced by org-level Environments (ADR-0071): \
         `{name}` is now the org Environment `/v1/orgs/{org}/environments/{name}`, \
         administered by an org admin (who also decides, via \
         `/v1/orgs/{org}/environments/{name}/eligibility`, whether `{repo}` may deploy there). \
         `{repo}`'s own stricter rules are its project overlay, written at \
         `PUT /v1/orgs/{org}/environments/{name}/projects/{repo}/overlay`; its \
         privileges are an org admin's grant at \
         `/v1/orgs/{org}/environments/{name}/projects/{repo}/privilege-grant`. \
         Read all of it at `GET /v1/repos/{org}/{repo}/environments/{name}`"
    ))
}

/// **Retired** (ADR-0071 §10): per-repo environments were migrated to org-level
/// Environments — each repo's old rules became its tighten-only overlay — and
/// this write would edit a table nothing reads any more. Always 410 with a
/// pointer to the replacement.
#[utoipa::path(put, path = "/v1/repos/{org}/{repo}/environments/{name}", params(("org" = String, Path, description = "repo owner"), ("repo" = String, Path, description = "repo name"), ("name" = String, Path, description = "Environment name")), summary = "Retired: per-repo environments are org-level Environments now", responses((status = 410, description = "gone; the body says where it went")))]
async fn put_environment(
    Path((org, repo, name)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    Err(per_repo_environment_writes_gone(&org, &repo, &name))
}

/// One Environment as this repo's Project sees it (ADR-0071): its baseline,
/// the Project's overlay, the effective rules admission enforces, and the
/// Project's privilege grant. 404 for an Environment that does not exist or
/// that the Project has nothing to do with (not eligible, no overlay, no
/// grant). Read capability.
#[utoipa::path(get, path = "/v1/repos/{org}/{repo}/environments/{name}", params(("org" = String, Path, description = "repo owner"), ("repo" = String, Path, description = "repo name"), ("name" = String, Path, description = "Environment name")), summary = "One environment as this project sees it: baseline, overlay, effective", responses((status = 200, body = org_environments::ProjectEnvironmentDto), (status = 404, description = "unknown, or not this project's")))]
async fn get_environment(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo, name)): Path<(String, String, String)>,
) -> Result<Json<org_environments::ProjectEnvironmentDto>, ApiError> {
    let scope = rbac_scope(&org, Some(&repo));
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let store = st
        .environment_governance
        .as_ref()
        .ok_or(ApiError::NotFound)?;
    let governance = store
        .deploy_governance(&org, &repo, &name)
        .await
        .map_err(org_environments::org_environment_api_error)?
        .filter(|g| g.eligible || g.overlay.is_some() || g.privilege_grant.is_some())
        .ok_or(ApiError::NotFound)?;
    let dto: org_environments::ProjectEnvironmentDto = (&governance).into();
    Ok(Json(people::shown(st.identities.as_deref(), dto).await))
}

/// The Environments this repo's Project may deploy into or holds an overlay
/// or privilege grant in (ADR-0071), by name, each with its baseline,
/// overlay and effective rules computed server-side. Read capability.
#[utoipa::path(get, path = "/v1/repos/{org}/{repo}/environments", params(("org" = String, Path, description = "repo owner"), ("repo" = String, Path, description = "repo name")), summary = "The environments this project may deploy into, with baseline/overlay/effective rules", responses((status = 200, body = [org_environments::ProjectEnvironmentDto])))]
async fn list_environments(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
) -> Result<Json<Vec<org_environments::ProjectEnvironmentDto>>, ApiError> {
    let scope = rbac_scope(&org, Some(&repo));
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let store = st
        .environment_governance
        .as_ref()
        .ok_or(ApiError::NotFound)?;
    let governance = store
        .project_environment_governance(&org, &repo)
        .await
        .map_err(org_environments::org_environment_api_error)?;
    let dtos: Vec<org_environments::ProjectEnvironmentDto> =
        governance.iter().map(Into::into).collect();
    Ok(Json(people::shown(st.identities.as_deref(), dtos).await))
}

/// **Retired** (ADR-0071 §10), like [`put_environment`]: always 410 with a
/// pointer. An org Environment is deleted by an org admin; a Project's
/// overlay by its own endpoint.
#[utoipa::path(delete, path = "/v1/repos/{org}/{repo}/environments/{name}", params(("org" = String, Path, description = "repo owner"), ("repo" = String, Path, description = "repo name"), ("name" = String, Path, description = "Environment name")), summary = "Retired: per-repo environments are org-level Environments now", responses((status = 410, description = "gone; the body says where it went")))]
async fn delete_environment(
    Path((org, repo, name)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    Err(per_repo_environment_writes_gone(&org, &repo, &name))
}

/// The secret coverage matrix for a repo (ADR-0037 D, editable since ADR-0060):
/// each key's effective status in the **repo default** column and in each
/// environment column — `set` (a value at exactly that scope), `inherited`
/// (resolves from a broader scope, with `inherited_from` naming which),
/// `silenced` (unset on purpose), or `unset`. Post-inheritance, so a key defined
/// once at repo scope never reads as missing anywhere.
///
/// Names + status only, never values — the same `Administer` capability as
/// listing secrets. This is the read model behind the Project Secrets editor,
/// which writes through the scoped `/v1/secrets` endpoints.
#[utoipa::path(get, path = "/v1/repos/{org}/{repo}/secrets/matrix", summary = "The secret coverage matrix - names + status, never values", responses((status = 200, body = SecretMatrix)))]
async fn secret_matrix(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
) -> Result<Json<SecretMatrix>, ApiError> {
    let scope = rbac_scope(&org, Some(&repo));
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    // The matrix is a read (and annotation) surface over the same scopes
    // as `/v1/secrets`, so it is held to the same rule (redteam auth-4).
    refuse_reserved_secret_org(&org)?;
    let governance = st
        .environment_governance
        .as_ref()
        .ok_or(ApiError::NotFound)?;
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;

    // The environment columns are the Environments this Project may deploy
    // into, plus any it still holds an overlay or grant in (ADR-0071): every
    // EnvironmentProjectSecretScope its Deploy Runs could resolve, and none
    // of another Project's.
    let env_governance = governance
        .project_environment_governance(&org, &repo)
        .await
        .map_err(org_environments::org_environment_api_error)?;
    // The Environments it may deploy into: the only ones whose org values
    // its Runs can resolve, so the only ones whose org key names it reads.
    let eligible: std::collections::BTreeSet<String> = env_governance
        .iter()
        .filter(|g| g.eligible)
        .map(|g| g.environment.name.clone())
        .collect();
    let env_names: Vec<String> = env_governance
        .into_iter()
        .map(|g| g.environment.name)
        .collect();

    // The two broader scopes, kept apart (not merged as "inherited") so a cell
    // can name where it falls through FROM — the difference between overriding
    // the repo default and overriding an org-wide value.
    let keys_at = |scope: scarab_secrets::SecretScope| async move {
        secrets
            .list_scoped(&scope)
            .await
            .map(|v| v.into_iter().collect::<std::collections::BTreeSet<_>>())
            .map_err(secret_err)
    };
    let org_keys = keys_at(scarab_secrets::SecretScope::Org { org: org.clone() }).await?;
    let repo_keys = keys_at(scarab_secrets::SecretScope::Repo {
        org: org.clone(),
        repo: repo.clone(),
    })
    .await?;

    // Keys defined directly at each environment's scope, and the org's
    // values for each environment (which sit between the two: ahead of the
    // repo default, behind the repo's own value for the environment).
    let mut env_keys: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
        std::collections::BTreeMap::new();
    let mut org_env_keys: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
        std::collections::BTreeMap::new();
    let mut all_keys: std::collections::BTreeSet<String> =
        org_keys.union(&repo_keys).cloned().collect();
    for name in &env_names {
        if eligible.contains(name) {
            let keys = keys_at(scarab_secrets::SecretScope::OrgEnvironment {
                org: org.clone(),
                environment: name.clone(),
            })
            .await?;
            all_keys.extend(keys.iter().cloned());
            org_env_keys.insert(name.clone(), keys);
        }
        let keys = keys_at(scarab_secrets::SecretScope::EnvironmentProject {
            org: org.clone(),
            project: repo.clone(),
            environment: name.clone(),
        })
        .await?;
        all_keys.extend(keys.iter().cloned());
        env_keys.insert(name.clone(), keys);
    }

    // Advisory annotations. A deployment with no coverage store still gets a
    // matrix — it just has nothing marked (the markers are not correctness).
    let mut silenced: std::collections::BTreeSet<(String, String)> =
        std::collections::BTreeSet::new();
    if let Some(store) = st.secret_coverage.as_ref() {
        for (column, key) in store
            .silenced(&org, &repo)
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?
        {
            silenced.insert((column.unwrap_or_default(), key));
        }
    }
    // A marker on a key that no longer exists anywhere would otherwise be
    // invisible; surface those rows so the annotation can be cleaned up.
    all_keys.extend(silenced.iter().map(|(_, key)| key.clone()));

    let mut columns = vec![REPO_DEFAULT_COLUMN.to_string()];
    columns.extend(env_names.iter().cloned());

    let keys = all_keys
        .into_iter()
        .map(|key| {
            let mut status = std::collections::BTreeMap::new();
            let mut inherited_from = std::collections::BTreeMap::new();
            let mut overrides = std::collections::BTreeMap::new();
            for column in &columns {
                // Where a value sits at *exactly* this column's scope.
                let set_here = if column == REPO_DEFAULT_COLUMN {
                    repo_keys.contains(&key)
                } else {
                    env_keys.get(column).is_some_and(|k| k.contains(&key))
                };
                // The nearest broader scope that also holds the key: what an
                // unset cell falls through to, or what a set cell hides.
                let broader = if column != REPO_DEFAULT_COLUMN
                    && org_env_keys.get(column).is_some_and(|k| k.contains(&key))
                {
                    Some("org_environment")
                } else if column != REPO_DEFAULT_COLUMN && repo_keys.contains(&key) {
                    Some("repo")
                } else if org_keys.contains(&key) {
                    Some("org")
                } else {
                    None
                };
                let from = if set_here { None } else { broader };
                let s = match (set_here, from) {
                    (true, _) => {
                        if let Some(hidden) = broader {
                            overrides.insert(column.clone(), hidden.to_string());
                        }
                        "set"
                    }
                    (false, Some(origin)) => {
                        inherited_from.insert(column.clone(), origin.to_string());
                        "inherited"
                    }
                    // Only a genuinely empty cell can be silenced.
                    (false, None) if silenced.contains(&(column.clone(), key.clone())) => {
                        "silenced"
                    }
                    (false, None) => "unset",
                };
                status.insert(column.clone(), s.to_string());
            }
            SecretMatrixRow {
                key,
                status,
                inherited_from,
                overrides,
            }
        })
        .collect();

    Ok(Json(SecretMatrix {
        columns,
        environments: env_names,
        keys,
    }))
}

/// The org's secret list (Org Settings › Secrets): each key the org sets,
/// in the **org default** column and in a column per org Environment —
/// `set` (a value at exactly that scope), `inherited` (an Environment column
/// falling through to the org default) or `unset` — and, per column, the
/// repositories that set their own value in front of it: their repository
/// default in front of the org default, their value for an Environment in
/// front of the org's value for it. An Environment column that falls to the
/// org default names both kinds: there a repository default wins too.
///
/// Names + status only, never values; `Administer` on the org, like
/// listing its secrets.
#[utoipa::path(get, path = "/v1/orgs/{org}/secrets/matrix", params(("org" = String, Path, description = "org")), summary = "The org's secret list - names + status, never values", responses((status = 200, body = OrgSecretMatrix), (status = 404, description = "secrets not configured")))]
async fn org_secret_matrix(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<OrgSecretMatrix>, ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    refuse_reserved_secret_org(&org)?;
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;
    let mut env_names: Vec<String> = match st.org_environments.as_ref() {
        Some(store) => store
            .list_org_environments(&org)
            .await
            .map_err(org_environments::org_environment_api_error)?
            .into_iter()
            .map(|e| e.name)
            .collect(),
        None => Vec::new(),
    };
    env_names.sort();

    type Keys = std::collections::BTreeSet<String>;
    // One read for the whole org: its own keys, its keys for each
    // Environment, and the repositories' own values by the column they
    // stand in front of (a repository default by the org default's column,
    // a value for an Environment by that Environment's).
    let mut org_keys = Keys::new();
    let mut org_env_keys: std::collections::BTreeMap<String, Keys> = env_names
        .iter()
        .map(|name| (name.clone(), Keys::new()))
        .collect();
    let mut own: std::collections::BTreeMap<(String, String), Vec<String>> = Default::default();
    for (scope, keys) in secrets.secret_scopes(&org).await.map_err(secret_err)? {
        use scarab_secrets::SecretScope;
        let (column, project) = match scope {
            SecretScope::Org { .. } => {
                org_keys.extend(keys);
                continue;
            }
            SecretScope::OrgEnvironment { environment, .. } => {
                // A value left under an Environment that no longer exists
                // has no column.
                if let Some(column) = org_env_keys.get_mut(&environment) {
                    column.extend(keys);
                }
                continue;
            }
            SecretScope::Repo { repo, .. } => (REPO_DEFAULT_COLUMN.to_string(), repo),
            SecretScope::EnvironmentProject {
                project,
                environment,
                ..
            } if org_env_keys.contains_key(&environment) => (environment, project),
            SecretScope::EnvironmentProject { .. } => continue,
        };
        for key in keys {
            own.entry((column.clone(), key))
                .or_default()
                .push(project.clone());
        }
    }

    // A key appears when the org sets it somewhere; a key only repositories
    // set is theirs, listed on their own Secrets tabs.
    let mut all_keys: Keys = org_keys.clone();
    for keys in org_env_keys.values() {
        all_keys.extend(keys.iter().cloned());
    }
    let mut columns = vec![REPO_DEFAULT_COLUMN.to_string()];
    columns.extend(env_names.iter().cloned());
    let keys = all_keys
        .into_iter()
        .map(|key| {
            let mut status = std::collections::BTreeMap::new();
            let mut repos_with_own = std::collections::BTreeMap::new();
            for column in &columns {
                let set_here = if column == REPO_DEFAULT_COLUMN {
                    org_keys.contains(&key)
                } else {
                    org_env_keys.get(column).is_some_and(|k| k.contains(&key))
                };
                let s = if set_here {
                    "set"
                } else if column != REPO_DEFAULT_COLUMN && org_keys.contains(&key) {
                    "inherited"
                } else {
                    "unset"
                };
                status.insert(column.clone(), s.to_string());
                let mut repos: Vec<String> = own
                    .get(&(column.clone(), key.clone()))
                    .cloned()
                    .unwrap_or_default();
                // An Environment column that falls to the org default has a
                // repository default in front of it too, wherever the
                // repository sets one.
                if s == "inherited" {
                    if let Some(defaults) = own.get(&(REPO_DEFAULT_COLUMN.to_string(), key.clone()))
                    {
                        repos.extend(defaults.iter().cloned());
                    }
                }
                if !repos.is_empty() {
                    repos.sort();
                    repos.dedup();
                    repos_with_own.insert(column.clone(), repos);
                }
            }
            OrgSecretMatrixRow {
                key,
                status,
                repos_with_own,
            }
        })
        .collect();
    Ok(Json(OrgSecretMatrix {
        columns,
        environments: env_names,
        keys,
    }))
}

/// Mark a coverage cell as **intentionally unset** (ADR-0037 D). Purely
/// advisory: it silences one cell of the matrix and has no effect on secret
/// resolution, admission, or any run. Idempotent. `Administer`, like the rest of
/// the secret surface.
#[utoipa::path(
    put,
    path = "/v1/repos/{org}/{repo}/secrets/matrix/silenced",
    summary = "Mark a coverage cell intentionally unset (advisory)",
    request_body = SilenceCellRequest,
    responses(
        (status = 204, description = "marked (idempotent)"),
        (status = 404, description = "coverage annotations not configured")
    )
)]
async fn silence_secret_cell(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    Json(req): Json<SilenceCellRequest>,
) -> Result<StatusCode, ApiError> {
    let scope = rbac_scope(&org, Some(&repo));
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    // The matrix is a read (and annotation) surface over the same scopes
    // as `/v1/secrets`, so it is held to the same rule (redteam auth-4).
    refuse_reserved_secret_org(&org)?;
    let store = st.secret_coverage.as_ref().ok_or(ApiError::NotFound)?;
    if req.key.is_empty() {
        return Err(ApiError::BadRequest("key is required".into()));
    }
    store
        .silence(&org, &repo, coverage_column(&req.environment), &req.key)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Drop an "intentionally unset" marker (ADR-0037 D). Idempotent.
#[utoipa::path(
    delete,
    path = "/v1/repos/{org}/{repo}/secrets/matrix/silenced",
    summary = "Drop an intentionally-unset marker (advisory)",
    params(
        ("key" = String, Query, description = "secret key"),
        ("environment" = Option<String>, Query, description = "environment column; omitted = the repo default")
    ),
    responses(
        (status = 204, description = "cleared (idempotent)"),
        (status = 404, description = "coverage annotations not configured")
    )
)]
async fn unsilence_secret_cell(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    Query(q): Query<SilenceCellRequest>,
) -> Result<StatusCode, ApiError> {
    let scope = rbac_scope(&org, Some(&repo));
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    // The matrix is a read (and annotation) surface over the same scopes
    // as `/v1/secrets`, so it is held to the same rule (redteam auth-4).
    refuse_reserved_secret_org(&org)?;
    let store = st.secret_coverage.as_ref().ok_or(ApiError::NotFound)?;
    if q.key.is_empty() {
        return Err(ApiError::BadRequest("key is required".into()));
    }
    store
        .unsilence(&org, &repo, coverage_column(&q.environment), &q.key)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

/// An optional environment name as a coverage column: `None` (or an empty
/// string, which no environment can be named) is the repo-default column.
fn coverage_column(environment: &Option<String>) -> scarab_project::CoverageColumn<'_> {
    environment.as_deref().filter(|e| !e.is_empty())
}

/// One registered forge connection, as global Settings renders it.
///
/// Carries the credential's **handle and whether it resolves** — never the
/// material. A connection is the unit an operator reasons about ("is my GitHub
/// App still wired up?"), so the DTO answers that without becoming a way to read
/// a secret back.
#[derive(Debug, Serialize, ToSchema)]
pub struct ConnectionDto {
    pub id: String,
    /// The Org this connection serves (git-bug 19b0a45); `null` = unassigned,
    /// visible to and editable by global admins only.
    pub org: Option<String>,
    /// `github` | `forgejo`.
    pub kind: String,
    /// The API base URL the adapter talks to (GHES / a self-hosted Forgejo).
    pub base_url: String,
    /// The forge's own web host, for deep links out of the UI.
    pub web_url: String,
    /// The `_forge`-scoped handle the credential lives under. An opaque name,
    /// not the secret.
    pub credential_ref: String,
    /// Does `credential_ref` actually resolve to material right now? The single
    /// most common breakage (a DB restored without its secrets, a reseed that
    /// never happened) is invisible until a run fails — this surfaces it.
    pub credential_present: bool,
    /// Unix-ms of the most recent accepted webhook delivery from this **forge
    /// kind**, if any. Deliveries are recorded per kind (the replay
    /// guard is keyed that way), so with two connections of one kind this is a
    /// per-kind liveness signal, not a per-connection one.
    pub last_delivery_at: Option<i64>,
    /// How many repositories are enabled through this connection: its repo
    /// bindings, each a Project. A count, not the list: a
    /// connection can hold thousands. The org's repositories page
    /// (`GET /v1/orgs/{org}/repos?connection=`) lists them.
    pub enabled_repos: u64,
    /// Can the forge enumerate what this credential reaches? Gates the re-sync
    /// affordance: GitHub can, so a drifted registry is healable; an adapter that
    /// cannot should not offer a button that always errors.
    pub supports_resync: bool,
    /// Is this connection managed declaratively (config-owned) and therefore
    /// read-only here? A connection has exactly one owner —
    /// the `connections:` config or the database — and this says which, so the
    /// UI never offers an edit the next boot would silently revert.
    pub managed_by_config: bool,
    /// Can this connection's app configuration be checked against what Scarab
    /// needs (`GET …/preflight`)? Decided from the kind, like `supports_resync`
    /// and for the same reason: the check is a live forge round-trip, so the
    /// list must not perform one per row just to discover the button is
    /// pointless. The endpoint itself remains the authority.
    pub supports_preflight: bool,
    /// The GitHub App installation this connection is (`github-install-<n>`);
    /// `null` for every other kind.
    pub installation_id: Option<u64>,
    /// The forge's immutable id of the account the connection serves (a
    /// GitHub installation's `account.id`), recorded from its installation
    /// delivery; `null` until one arrives, and for every other kind.
    pub account_id: Option<u64>,
    /// That account's login, for display: refreshed on every installation
    /// delivery, so a renamed account shows its current name. Never what
    /// decides which Org the connection may serve (`account_id` does).
    /// `null` until a delivery records it, and for every other kind.
    pub account_login: Option<String>,
}

/// `POST /v1/connections` body (the manual path): the forge to
/// connect and the credential to reach it with.
///
/// `credential` is **write-only** — it is written through to `SecretProvider`
/// under a server-generated handle and never appears in any response. There is
/// deliberately no "update the credential" field on the read DTO: a secret you
/// can read back is a secret you have leaked.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateConnectionRequest {
    /// The Org the connection serves (git-bug 19b0a45): the forge owner whose
    /// repositories it binds. The caller must administer it; the first
    /// connection of an Org that does not exist yet needs a global admin.
    pub org: String,
    /// `forgejo`. GitHub is not creatable here — installing the App *is* its
    /// registration, so a create form for it could not work.
    pub kind: String,
    /// The instance root Scarab talks to (e.g. `https://codeberg.org`). A
    /// trailing slash is normalized away.
    pub base_url: String,
    /// The forge access token. Write-only (see the struct docs).
    pub credential: String,
}

/// `POST /v1/connections` response: the created connection's id and the
/// generated handle its credential now lives under. Not the credential.
#[derive(Debug, Serialize, ToSchema)]
pub struct CreatedConnectionDto {
    pub id: String,
    /// The server-generated `_forge`-scoped handle. Echoed so an operator can
    /// correlate the row with its secret; it is a name, not a value.
    pub credential_ref: String,
}

/// `GET /v1/connections` query.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ListConnectionsQuery {
    /// Only the connections serving this Org.
    #[serde(default)]
    pub org: Option<String>,
}

/// `POST /v1/connections/{id}/resync` body: what the forge reports, compared
/// with what is enabled.
#[derive(Debug, Serialize, ToSchema)]
pub struct ResyncResultDto {
    /// Repos of the connection's Org the forge reports that are not enabled.
    /// Re-sync does not enable them; an admin does, from the org's
    /// repositories page.
    pub available: Vec<String>,
    /// Repos that were already Projects, bound through a connection that does
    /// not serve their owner (unassigned, or another Org's), and now bound
    /// through this one with their Projects (git-bug 19b0a45).
    pub moved: Vec<String>,
    /// Repos the forge reports that are neither available nor moved: owned by
    /// another account than the connection's Org, already bound through
    /// another connection that serves an Org, or reported to a connection that
    /// serves no Org yet.
    pub skipped: Vec<String>,
    /// How many bindings the forge confirms. Reported rather than acted on:
    /// see the handler's note on why re-sync never unbinds.
    pub confirmed: usize,
}

/// The reserved secret-scope org under which forge-connection credentials live
/// (ADR-0046). A `ForgeConnection` row carries only `credential_ref` — the key
/// within this scope; the material (GitHub App PEM / Forgejo token) is fetched
/// here at use-time and never persisted on the connection.
pub const FORGE_CREDENTIALS_ORG: &str = "_forge";

/// The key, in [`FORGE_CREDENTIALS_ORG`], of the server's GitHub App
/// credential. Every GitHub installation connection points at it: the App
/// key is shared across installations, whichever org each serves.
pub const GITHUB_APP_CREDENTIAL_REF: &str = "github-app";

/// Org names Scarab keeps for itself: every `_`-prefixed name. Its own
/// credential scopes live there — [`FORGE_CREDENTIALS_ORG`] and
/// [`plugin::store::PLUGIN_CONNECTION_CREDENTIALS_ORG`] — so no Project is homed in
/// one (it would inherit those secrets; the registry's `bind_repo` refuses it
/// on every path), no plugin is installed into one, and `/v1/secrets`
/// reaches only `_forge` among them (git-bug 97223c7).
pub use scarab_forge::is_reserved_org;

/// `400` when `org` is reserved ([`is_reserved_org`]); `use_` names what it
/// was refused for.
pub(crate) fn refuse_reserved_org(org: &str, use_: &str) -> Result<(), ApiError> {
    if is_reserved_org(org) {
        return Err(ApiError::BadRequest(format!(
            "`{org}` is a reserved org name (`_`-prefixed names are Scarab's own): \
             it cannot {use_}"
        )));
    }
    Ok(())
}

/// The orgs `/v1/secrets` may address: every real one and, of the reserved
/// ones, only [`FORGE_CREDENTIALS_ORG`] — the forge App key is documented to
/// be written there through this endpoint. Plugin connection credentials
/// have their own API.
fn refuse_reserved_secret_org(org: &str) -> Result<(), ApiError> {
    if org == FORGE_CREDENTIALS_ORG {
        return Ok(());
    }
    refuse_reserved_org(org, "hold secrets written through /v1/secrets")
}

/// The gate in front of every `/v1/connections*` endpoint: the caller must be
/// able to administer *some* Org (or hold the global role). A caller who
/// administers nothing is refused 403 here, before any connection is looked
/// at; which connections it may then see or act on is decided per
/// connection ([`authorize_connection`], git-bug 19b0a45).
///
/// Returns the caller and whether it administers globally. On a virgin
/// install no Org exists yet, so bootstrapping the first connection needs
/// the global role, the asymmetry `/v1/me` reports via `global_admin`.
async fn connection_caller(st: &AppState, headers: &HeaderMap) -> Result<(Caller, bool), ApiError> {
    let caller = authenticate(st, headers, Action::Administer).await?;
    let global = caller.may_globally(Action::Administer);
    if !global && administrable_orgs(st, &caller).await?.is_empty() {
        return Err(ApiError::Forbidden);
    }
    Ok((caller, global))
}

/// May `caller` administer connection `conn`? `Administer` on the Org the
/// connection serves; a global admin may act on any, and only a global
/// admin on an unassigned one (`org` NULL).
async fn may_administer_connection(
    st: &AppState,
    caller: &Caller,
    global: bool,
    conn: &scarab_forge::ForgeConnection,
) -> Result<bool, ApiError> {
    if global {
        return Ok(true);
    }
    match &conn.org {
        Some(org) => {
            caller
                .may(
                    st,
                    Action::Administer,
                    &scarab_identity::Scope::Org(org.clone()),
                )
                .await
        }
        None => Ok(false),
    }
}

/// Load connection `id` for a caller who must administer it (git-bug
/// 19b0a45): `Administer` on the connection's Org, or the global role.
///
/// A connection of an Org the caller does not administer answers **404**,
/// the same as one that does not exist: an org admin learns nothing about
/// another Org's connections, not even that the id is taken.
async fn authorize_connection(
    st: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<scarab_forge::ForgeConnection, ApiError> {
    let (caller, global) = connection_caller(st, headers).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    let conn = connections
        .get_connection(id)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .ok_or(ApiError::NotFound)?;
    if !may_administer_connection(st, &caller, global, &conn).await? {
        return Err(ApiError::NotFound);
    }
    Ok(conn)
}

/// First path segments of the web UI that an Org name would shadow:
/// `/<org>/<repo>` is a Project's page, so an Org named like one of these
/// could not reach its Projects (git-bug 19b0a45).
pub const RESERVED_ORG_NAMES: &[&str] = &["settings", "orgs", "account", "security"];

/// Why `org` cannot name an Org a connection serves, or `None` when it can
/// (git-bug 19b0a45). One rule for the API and the `connections:` config.
///
/// Non-empty, at most 100 characters, no `/`, no whitespace and no control
/// characters (it is a path segment of `/orgs/{org}/...` and must be able to
/// match a forge owner), not `.` or `..` (a URL cannot address them), not
/// `_`-prefixed (Scarab's own), and not one of [`RESERVED_ORG_NAMES`].
pub fn org_name_problem(org: &str) -> Option<String> {
    if org.is_empty() {
        return Some("org is required: the org this connection serves".into());
    }
    if org.chars().count() > 100 {
        return Some("an org name is at most 100 characters".into());
    }
    if org.contains('/') || org.chars().any(char::is_whitespace) {
        return Some(format!(
            "`{org}` is not an org name: it may not contain `/` or spaces"
        ));
    }
    if org.chars().any(char::is_control) {
        return Some("an org name may not contain control characters".into());
    }
    if org == "." || org == ".." {
        return Some(format!(
            "`{org}` is not an org name: a URL cannot address it"
        ));
    }
    if is_reserved_org(org) {
        return Some(format!(
            "`{org}` is a reserved org name (`_`-prefixed names are Scarab's own)"
        ));
    }
    if RESERVED_ORG_NAMES.contains(&org) {
        return Some(format!(
            "`{org}` is reserved: it is the first part of a Scarab web address, so its \
             projects' pages could not be reached"
        ));
    }
    None
}

/// Put `org` in the Org list before anything keyed by it is written
/// (git-bug 19b0a45): every org-keyed write calls this first, so an Org
/// exists as soon as anything in it does, and an installation of a
/// same-named account does not join it by name. No registry wired = no Org
/// list to keep.
pub(crate) async fn note_org(st: &AppState, org: &str) -> Result<(), ApiError> {
    if let Some(connections) = st.connections.as_ref() {
        connections
            .record_org(org)
            .await
            .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
    }
    Ok(())
}

/// [`org_name_problem`] as a 400.
fn validate_org_name(org: &str) -> Result<(), ApiError> {
    match org_name_problem(org) {
        Some(problem) => Err(ApiError::BadRequest(problem)),
        None => Ok(()),
    }
}

/// The forge adapter for **one connection** (ADR-0060) — the port the onboarding
/// endpoints act through.
///
/// Not `st.forge`: that port routes each call by resolving its repo through the
/// registry, and every question here is asked of a connection that may have
/// nothing bound yet ("what can this credential reach?", "put a hook on this repo
/// I am about to bind"). Falls back to `st.forge` when no factory is wired, which
/// is exactly what a test with one fake adapter means.
async fn connection_adapter(
    st: &AppState,
    conn: &scarab_forge::ForgeConnection,
) -> Result<Arc<dyn scarab_forge::ForgePort>, ApiError> {
    match st.forge_adapters.as_ref() {
        Some(factory) => factory
            .adapter_for_connection(conn)
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string())),
        None => st.forge.clone().ok_or(ApiError::NotFound),
    }
}

/// Where a forge's deliveries land — the callback URL a registered hook posts to
/// (ADR-0046: separate endpoints per forge, each bound to its adapter and
/// verification secret, so there is no payload-sniffing on a shared path).
fn forge_webhook_url(public_url: &str, kind: scarab_forge::ForgeKind) -> String {
    format!(
        "{}/webhooks/{}",
        public_url.trim_end_matches('/'),
        kind.as_str()
    )
}

/// Can only a forge running on *this very host* deliver to `url`?
///
/// The dev default for `SCARAB_PUBLIC_URL` is loopback, and a forge will happily
/// register a hook pointing at it — so the deployment looks healthy and the
/// deliveries go to the forge's own localhost forever. Worth a warning at the
/// moment the hook is created, which is the last point anyone is watching.
fn is_loopback_callback(url: &str) -> bool {
    let authority = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    // Strip userinfo, then the port — but not the colons inside a bracketed v6
    // literal (`[::1]:8080`).
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    host.eq_ignore_ascii_case("localhost")
        || host.eq_ignore_ascii_case("ip6-localhost")
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The registered forge connections and their health (ADR-0060 part C) — what
/// the global Settings **Connections** section renders.
///
/// Read-only, and per Org (git-bug 19b0a45): the caller sees the connections
/// of the Orgs it administers, and a global admin also sees the unassigned
/// ones. No credential material is ever returned — only whether the handle
/// resolves.
#[utoipa::path(
    get,
    path = "/v1/connections",
    summary = "Registered forge connections, how many repositories each has enabled, and their health",
    params(("org" = Option<String>, Query, description = "only the connections serving this org")),
    responses(
        (status = 200, body = [ConnectionDto]),
        (status = 403, description = "requires Administer on an org"),
        (status = 404, description = "no connection registry wired")
    )
)]
async fn list_connections(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListConnectionsQuery>,
) -> Result<Json<Vec<ConnectionDto>>, ApiError> {
    let (caller, global) = connection_caller(&st, &headers).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;

    // Only the connections of Orgs the caller administers (git-bug 19b0a45);
    // an unassigned one only to a global admin.
    let mut conns = Vec::new();
    for conn in connections
        .list_connections()
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
    {
        if let Some(org) = q.org.as_deref() {
            if conn.org.as_deref() != Some(org) {
                continue;
            }
        }
        if may_administer_connection(&st, &caller, global, &conn).await? {
            conns.push(conn);
        }
    }
    // Ownership (ADR-0060 part D), read once for the whole page: the durable
    // marker boot provisioning writes, not a guess.
    let config_owned: std::collections::BTreeSet<String> = connections
        .config_owned_connection_ids()
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .into_iter()
        .collect();
    let mut out = Vec::with_capacity(conns.len());
    for conn in conns {
        let enabled_repos = connections
            .repo_count_of(&conn.id)
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
        let credential_present = credential_present(&st, &conn).await;
        let last_delivery_at = connections
            .last_delivery_at(conn.kind)
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
        // Which adapters implement `list_accessible_repos`. Decided from the kind
        // rather than probed: probing means a live forge round-trip per connection
        // on every render of the Settings page. This only decides whether a button
        // is offered — `POST …/resync` is the authority and answers 501 if an
        // adapter really cannot. Both shipped adapters can enumerate as of
        // ADR-0060 slice 5 (`/user/repos` on Forgejo), which is also what lets the
        // bind pick-list exist.
        // Listed per kind rather than as "anything wired", so a future adapter
        // that cannot enumerate has to be added here deliberately instead of
        // inheriting a button that always errors.
        //
        // A config-owned connection offers it to nobody regardless (ADR-0060
        // part D): re-sync WRITES bindings, and config declares the repos it
        // owns, so an extra binding from here would be a change with no home in
        // the source that is authoritative for it — drift by another name.
        let managed_by_config = config_owned.contains(&conn.id);
        let supports_resync = (st.forge.is_some() || st.forge_adapters.is_some())
            && matches!(
                conn.kind,
                scarab_forge::ForgeKind::GitHub | scarab_forge::ForgeKind::Forgejo
            )
            && !managed_by_config;
        // Only GitHub can be asked what it granted (`GET /app`), and only in App
        // mode — which is also the only forge with the failure this checks for:
        // an App whose event subscription or `statuses` grant is empty looks
        // perfectly healthy from every other angle.
        let supports_preflight = (st.forge.is_some() || st.forge_adapters.is_some())
            && conn.kind == scarab_forge::ForgeKind::GitHub;
        out.push(ConnectionDto {
            web_url: forge_web_host(conn.kind, &conn.base_url),
            id: conn.id,
            org: conn.org,
            kind: conn.kind.as_str().to_string(),
            base_url: conn.base_url,
            credential_ref: conn.credential_ref,
            credential_present,
            last_delivery_at,
            enabled_repos,
            supports_resync,
            supports_preflight,
            managed_by_config,
            installation_id: conn.installation_id,
            account_id: conn.account_id,
            account_login: conn.account_login,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(Json(out))
}

/// Does this connection's credential handle resolve to material right now?
///
/// Presence, not the value. A missing provider means we cannot tell, which reads
/// the same as absent here — either way the adapter cannot authenticate.
/// Resolution goes through the ONE path (ADR-0060 part D): a credential the
/// deployment supplies (`credential.env`/`file`, or the App PEM) is present even
/// though `SecretProvider` has never heard of it, and reporting it as MISSING
/// would be a lie that sends operators hunting a healthy connection.
async fn credential_present(st: &AppState, conn: &scarab_forge::ForgeConnection) -> bool {
    if st.credential_overrides.covers(conn) {
        return true;
    }
    match st.secrets.as_ref() {
        Some(secrets) => connection_credential(secrets.as_ref(), conn).await.is_ok(),
        None => false,
    }
}

/// One capability Scarab needs of a forge app, as the preflight reports it
/// (`scarab_forge::preflight::ForgeRequirement` on the wire).
#[derive(Debug, Serialize, ToSchema)]
pub struct CapabilityRequirementDto {
    /// `permission` | `event`.
    pub kind: String,
    /// The forge's own name for it (`statuses`, `push`) — the label on the
    /// setting an operator has to go and change.
    pub name: String,
    /// Minimum level for a permission (`read`/`write`/`admin`); absent for an
    /// event, which is subscribed or not.
    pub level: Option<String>,
    /// `required` | `recommended`.
    pub severity: String,
    /// What silently breaks without it.
    pub why: String,
}

impl From<&scarab_forge::preflight::ForgeRequirement> for CapabilityRequirementDto {
    fn from(r: &scarab_forge::preflight::ForgeRequirement) -> Self {
        Self {
            kind: r.kind.as_str().to_string(),
            name: r.name.to_string(),
            level: r.level.map(str::to_string),
            severity: r.severity.as_str().to_string(),
            why: r.why.to_string(),
        }
    }
}

/// A permission the forge reports as granted.
#[derive(Debug, Serialize, ToSchema)]
pub struct GrantedPermissionDto {
    pub name: String,
    pub level: String,
}

/// The result of checking a connection's app configuration against what Scarab
/// needs (the preflight) — the deeper cut of the same question
/// `credential_present` answers on the list.
///
/// Carries **no credential material**: granted permissions are names and levels,
/// events are names. Nothing here can authenticate to anything.
#[derive(Debug, Serialize, ToSchema)]
pub struct ConnectionPreflightDto {
    pub id: String,
    pub kind: String,
    /// `ok` — every required capability is granted; `degraded` — at least one is
    /// missing (runs will silently not trigger, or checks will silently not
    /// post); `unknown` — the forge could not be asked. Three values, not two:
    /// "I could not look" must never render as "you are fine".
    pub status: String,
    /// Did the forge actually answer? `false` for every `unknown`.
    pub checked: bool,
    /// Why the check could not run, when it could not — an adapter that cannot
    /// introspect, a credential that does not resolve, a forge that errored.
    pub unavailable_reason: Option<String>,
    /// Everything Scarab needs from this forge, so the answer is legible even
    /// when nothing could be checked.
    pub required: Vec<CapabilityRequirementDto>,
    /// The subset of `required` the forge does not currently grant. Empty on
    /// `ok`, and (necessarily) empty on `unknown` — read `status`, not this.
    pub missing: Vec<CapabilityRequirementDto>,
    /// What the forge says the app *is* granted, including grants Scarab does
    /// not need — an operator comparing against the App settings page wants the
    /// whole picture, and an over-broad grant is worth seeing.
    pub granted_permissions: Vec<GrantedPermissionDto>,
    /// The webhook events the forge will deliver, as it reports them.
    pub subscribed_events: Vec<String>,
}

/// The "could not check" answer, in one place so every reason produces the same
/// shape: no gaps claimed, the requirement list still rendered, and a sentence
/// saying why. Kept honest by construction — a caller cannot accidentally report
/// `ok` for a connection nobody managed to ask.
fn preflight_unknown(
    conn: &scarab_forge::ForgeConnection,
    required: Vec<CapabilityRequirementDto>,
    reason: String,
) -> ConnectionPreflightDto {
    ConnectionPreflightDto {
        id: conn.id.clone(),
        kind: conn.kind.as_str().to_string(),
        status: "unknown".into(),
        checked: false,
        unavailable_reason: Some(reason),
        required,
        missing: Vec::new(),
        granted_permissions: Vec::new(),
        subscribed_events: Vec::new(),
    }
}

/// **Preflight a connection** (git-bug 90644c6): diff the forge app's *actual*
/// granted permissions and subscribed events against what Scarab needs, and
/// report the gap.
///
/// This exists because both halves of a misconfigured GitHub App fail
/// *silently*:
///
///  - **No events subscribed.** GitHub delivers `installation` /
///    `installation_repositories` regardless, so the connection registers
///    itself and `GET /v1/repos` looks healthy — while no push ever starts a
///    run. The operator's only signal is that nothing happens.
///  - **No `statuses:write`.** Every status post 403s while the run itself goes
///    green, so the forge simply never shows a check.
///
/// Until now the only defence was documentation. `GET /v1/connections` already
/// answers "does the credential resolve"; this is the same question one level
/// deeper — *and is it allowed to do the things Scarab will ask of it*.
///
/// A live forge round-trip, so it is its **own endpoint** rather than fields on
/// the list: rendering Settings must not fan out a call per connection
/// unasked-for (the same reasoning that made `supports_resync` kind-derived
/// rather than probed).
///
/// It answers **200 with `status: "unknown"`**, not 501, when the adapter cannot
/// introspect. "Unknown" is a real health state the UI must render next to the
/// credential line, and the requirement list is still worth showing; a 501 would
/// force every caller to invent that state itself.
///
/// Never returns credential material — only names, levels and event ids.
#[utoipa::path(
    get,
    path = "/v1/connections/{id}/preflight",
    summary = "Diff a connection's granted permissions and subscribed events against what Scarab needs",
    params(("id" = String, Path, description = "connection id")),
    responses(
        (status = 200, body = ConnectionPreflightDto),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or no registry wired")
    )
)]
async fn connection_preflight(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ConnectionPreflightDto>, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;

    let required: Vec<CapabilityRequirementDto> = scarab_forge::preflight::required(conn.kind)
        .iter()
        .map(CapabilityRequirementDto::from)
        .collect();

    // No credential, no question to ask. Short-circuit BEFORE building an
    // adapter: the answer ("this connection cannot authenticate") is already
    // known, and the list's credential line is the place that says so.
    if !credential_present(&st, &conn).await {
        return Ok(Json(preflight_unknown(
            &conn,
            required,
            format!(
                "the credential `{}` does not resolve, so the forge cannot be asked",
                conn.credential_ref
            ),
        )));
    }

    // THIS connection's adapter, not the repo-routed port — the app's grants are
    // a connection-scoped fact, and a connection with nothing bound yet has no
    // repo to route through.
    let forge = match connection_adapter(&st, &conn).await {
        Ok(forge) => forge,
        Err(_) => {
            return Ok(Json(preflight_unknown(
                &conn,
                required,
                "no forge adapter is wired for this connection".into(),
            )))
        }
    };

    let granted = match forge.describe_capabilities().await {
        Ok(caps) => caps,
        // The adapter cannot look at all (Forgejo, or GitHub on a fixed token).
        Err(scarab_forge::ForgeError::Unsupported(what)) => {
            return Ok(Json(preflight_unknown(
                &conn,
                required,
                format!(
                    "{} cannot report its granted permissions or subscribed events ({what})",
                    conn.kind.as_str()
                ),
            )))
        }
        // It could have worked and did not — a forge outage, a revoked key. Also
        // unknown, but for a reason worth repeating verbatim.
        Err(e) => return Ok(Json(preflight_unknown(&conn, required, e.to_string()))),
    };

    let missing: Vec<CapabilityRequirementDto> =
        scarab_forge::preflight::missing(conn.kind, &granted)
            .into_iter()
            .map(CapabilityRequirementDto::from)
            .collect();
    let degraded = scarab_forge::preflight::is_degraded(conn.kind, &granted);
    Ok(Json(ConnectionPreflightDto {
        id: conn.id.clone(),
        kind: conn.kind.as_str().to_string(),
        status: if degraded { "degraded" } else { "ok" }.into(),
        checked: true,
        unavailable_reason: None,
        required,
        missing,
        granted_permissions: granted
            .permissions
            .iter()
            .map(|(name, level)| GrantedPermissionDto {
                name: name.clone(),
                level: level.clone(),
            })
            .collect(),
        subscribed_events: granted.events.iter().cloned().collect(),
    }))
}

/// What `GET /v1/about` reports about this process besides its version. The
/// start time is taken when the [`AppState`] is built, which is at startup.
#[derive(Debug, Clone, Default)]
pub struct ServerFacts {
    /// Unix milliseconds.
    pub started_at: i64,
    pub role: Option<String>,
    pub executor: Option<String>,
}

impl ServerFacts {
    fn started_now() -> Self {
        let started_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        Self {
            started_at,
            role: None,
            executor: None,
        }
    }
}

/// The git commit the server binary was built from, when the build recorded
/// one: image.yml passes `SCARAB_GIT_SHA` to the image build. A local build
/// has none.
const BUILD_COMMIT: Option<&str> = option_env!("SCARAB_GIT_SHA");

/// The server's version and how this deployment runs, for the web UI's About
/// page. Names what is configured, never a secret or a URL with credentials.
#[derive(Debug, Serialize, ToSchema)]
pub struct AboutDto {
    /// The server's version, e.g. `0.3.2`.
    pub version: String,
    /// The git commit the server was built from. `None` for a build that did
    /// not record one (a local build).
    pub commit: Option<String>,
    /// When this server process started, in unix milliseconds.
    pub started_at: i64,
    /// Which part of Scarab this process runs: `converged` (all of it), `api`,
    /// `scheduler` or `executor`.
    pub role: Option<String>,
    /// Where steps run: `k8s` (one Pod per step) or `local` (host processes).
    pub executor: Option<String>,
    /// People sign in through an OAuth/OIDC provider.
    pub login: bool,
    /// The server runs a GitHub App (`SCARAB_GITHUB_APP_ID` is set).
    pub github_app: bool,
    /// The plugin system is on.
    pub plugins: bool,
}

/// **This server's version and how it runs**: the web UI's About page. Any
/// signed-in caller may read it.
#[utoipa::path(
    get,
    path = "/v1/about",
    summary = "The server's version, build commit and how this deployment runs",
    responses(
        (status = 200, body = AboutDto),
        (status = 401, description = "not signed in")
    )
)]
async fn about(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<AboutDto>, ApiError> {
    authenticate(&st, &headers, Action::Read).await?;
    let github_app = match st.forge_adapters.as_ref() {
        Some(adapters) => !matches!(adapters.github_app().await, Ok(None)),
        None => false,
    };
    let facts = &st.server_facts;
    Ok(Json(AboutDto {
        version: env!("CARGO_PKG_VERSION").to_string(),
        commit: BUILD_COMMIT.filter(|c| !c.is_empty()).map(str::to_string),
        started_at: facts.started_at,
        role: facts.role.clone(),
        executor: facts.executor.clone(),
        login: st.auth.is_some(),
        github_app,
        plugins: st.plugins.is_some(),
    }))
}

/// How this server takes GitHub connections: whether it runs a GitHub App,
/// and the page that App is installed from.
#[derive(Debug, Serialize, ToSchema)]
pub struct GithubAppDto {
    /// The server runs in GitHub App mode (`SCARAB_GITHUB_APP_ID` is set), so
    /// installing the App on an account registers that account's connection.
    /// `false`: GitHub connections cannot be added from the web UI.
    pub app_mode: bool,
    /// Where an admin installs the App (`https://github.com/apps/<slug>/installations/new`).
    /// `None` when not in App mode, or when GitHub could not be asked.
    pub install_url: Option<String>,
    /// Why `install_url` is missing in App mode: the App key does not resolve,
    /// or GitHub answered with an error.
    pub unavailable_reason: Option<String>,
}

/// **The GitHub App's install page**, for the web UI's Add forge connection
/// dialog: a GitHub connection is added by installing the App, and the server
/// is the only one that can ask GitHub which App it is (`GET /app` with the
/// App's key returns its `html_url`).
///
/// A live GitHub call each time; it answers 200 with a reason, not an error,
/// when the call fails, so the dialog can still show its steps.
#[utoipa::path(
    get,
    path = "/v1/forges/github/app",
    summary = "The GitHub App this server runs and the page it is installed from",
    responses(
        (status = 200, body = GithubAppDto),
        (status = 403, description = "requires Administer on an org")
    )
)]
async fn github_app_info(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<GithubAppDto>, ApiError> {
    connection_caller(&st, &headers).await?;
    let none = |app_mode: bool, reason: Option<String>| GithubAppDto {
        app_mode,
        install_url: None,
        unavailable_reason: reason,
    };
    let Some(adapters) = st.forge_adapters.as_ref() else {
        return Ok(Json(none(false, None)));
    };
    let app = match adapters.github_app().await {
        Ok(Some(app)) => app,
        Ok(None) => return Ok(Json(none(false, None))),
        Err(e) => return Ok(Json(none(true, Some(e.to_string())))),
    };
    Ok(Json(match app.describe_capabilities().await {
        Ok(caps) => match caps.app_page {
            Some(page) => GithubAppDto {
                app_mode: true,
                install_url: Some(format!("{page}/installations/new")),
                unavailable_reason: None,
            },
            None => none(true, Some("GitHub did not return the App's page".into())),
        },
        Err(e) => none(true, Some(e.to_string())),
    }))
}

/// Re-sync a connection against the forge (ADR-0060 part C): ask the forge which
/// repos this credential reaches and report which of them are not enabled.
///
/// Enabling a repository is opt-in, so re-sync **creates no Project**. A repo
/// the forge reports that is not bound is listed in `available`; an admin
/// enables it from the org's repositories page (`POST
/// /v1/connections/{id}/repos`). A repo an admin disabled therefore stays
/// disabled.
///
/// The one change it makes is to an existing Project: a repo of this
/// connection's Org that is bound through a connection that does not serve
/// its owner (unassigned, or another Org's) moves to this one, with its
/// Project (git-bug 19b0a45). That is how an Org takes its repos back from a
/// legacy connection.
///
/// It **never unbinds**. Unbinding on a forge's say-so would let one failed
/// API page delete governance — Environments, secrets and RBAC hang off a
/// Project — so removal stays an explicit human act. `confirmed` reports the
/// overlap so a stale binding is still visible.
#[utoipa::path(
    post,
    path = "/v1/connections/{id}/resync",
    summary = "Report the repos the forge reaches that are not enabled, and move this org's Projects off connections that do not serve it",
    params(("id" = String, Path, description = "connection id")),
    responses(
        (status = 200, body = ResyncResultDto),
        (status = 404, description = "no such connection, or no registry/forge wired"),
        (status = 409, description = "the connection is managed by configuration (read-only)"),
        (status = 501, description = "this forge adapter cannot enumerate repos")
    )
)]
async fn resync_connection(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ResyncResultDto>, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    // Config-owned connections are read-only here (ADR-0060 part D): their repo
    // bindings are declared in the `connections:` block, so a binding moved by
    // re-sync would live outside the source that is authoritative for them —
    // drift by another name. Refuse BEFORE talking to the forge, and say where
    // the change belongs.
    if connections_config::is_config_owned(connections.as_ref(), &id)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
    {
        return Err(ApiError::Conflict(format!(
            "connection `{id}` is managed by configuration (ADR-0060 part D) — its repos are \
             declared in the `connections:` block. Add the repo there and redeploy."
        )));
    }
    // THIS connection's adapter, not the repo-routed port: enumeration is a
    // connection-scoped question, and a connection whose registry drifted to
    // empty has no repo left to route through.
    let forge = connection_adapter(&st, &conn).await?;

    let reported = match forge.list_accessible_repos().await {
        Ok(repos) => repos,
        Err(scarab_forge::ForgeError::Unsupported(what)) => {
            return Err(ApiError::NotImplemented(format!(
                "{} cannot enumerate repos ({what})",
                conn.kind.as_str()
            )))
        }
        Err(e) => return Err(ApiError::BadRequest(e.to_string())),
    };
    let known: std::collections::BTreeSet<scarab_forge::RepoRef> = connections
        .repos_of(&id)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .into_iter()
        .collect();

    let mut available = Vec::new();
    let mut moved = Vec::new();
    let mut skipped = Vec::new();
    let mut confirmed = 0usize;
    for repo in reported {
        let label = format!("{}/{}", repo.owner, repo.name);
        if known.contains(&repo) {
            // The forge reaches it, so a mark from an installation that
            // stopped covering it no longer holds.
            connections
                .clear_repo_unreachable(&id, &repo)
                .await
                .map_err(|e| ApiError::BadRequest(e.to_string()))?;
            confirmed += 1;
            continue;
        }
        // A connection serves only its own Org's repos (git-bug 19b0a45). A
        // credential that reaches another owner's repo does not make it this
        // Org's. An unassigned connection serves none: a global admin
        // assigns it first.
        if conn.org.as_deref() != Some(repo.owner.as_str()) || is_reserved_org(&repo.owner) {
            skipped.push(label);
            continue;
        }
        let existing = connections
            .resolve(&repo)
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
        match existing {
            // Not a Project: available to enable, and left alone.
            None => available.push(label),
            // A Project bound through a connection that does not serve its
            // owner moves here. Same mapping as every bind (Project = repo
            // name, Org = repo owner), so the Project is unchanged.
            Some(existing) if existing.connection.org.as_deref() != Some(repo.owner.as_str()) => {
                match connections
                    .bind_repo(&id, &repo, &repo.owner, &repo.name)
                    .await
                {
                    Ok(()) => moved.push(label),
                    Err(scarab_forge::RegistryError::BoundElsewhere { .. }) => skipped.push(label),
                    Err(e) => return Err(ApiError::BadRequest(e.to_string())),
                }
            }
            // Bound through another connection of this Org: it stays there.
            Some(_) => skipped.push(label),
        }
    }
    Ok(Json(ResyncResultDto {
        available,
        moved,
        skipped,
        confirmed,
    }))
}

/// Mint the ids for a manually-created connection: `(connection_id,
/// credential_ref)`.
///
/// Both are **server-generated** and correlated by construction, so a
/// connection can never be pointed at another connection's credential by an
/// operator typo — the handle is not an input. The random suffix keeps two
/// connections to the same host distinct (and their credentials separate),
/// which a host-derived name could not.
fn mint_connection_ids(kind: scarab_forge::ForgeKind) -> (String, String) {
    let suffix = Uuid::new_v4().simple().to_string();
    let id = format!("{}-{}", kind.as_str(), &suffix[..8]);
    let credential_ref = format!("{id}-credential");
    (id, credential_ref)
}

/// Create a forge connection with a **credential write-through** (ADR-0060 part
/// D): the token in the request body is stored in `SecretProvider` under a
/// server-generated handle in the reserved [`FORGE_CREDENTIALS_ORG`] scope, and
/// the connection row records only that handle.
///
/// This is the manual/UI half of part D and the reason Forgejo can be onboarded
/// at all: GitHub registers itself when the App is installed, but a Forgejo
/// instance has no such event, so without this endpoint its only route into the
/// registry was a hand-written database row.
///
/// The credential is **write-only** in the strong sense — it is written before
/// the connection row exists, never read back by any endpoint, and the response
/// carries only the generated handle. Order matters: writing the secret first
/// means a failure leaves an orphan secret (harmless, overwritten on retry)
/// rather than a connection whose credential never landed (a live row that
/// silently cannot authenticate).
#[utoipa::path(
    post,
    path = "/v1/connections",
    summary = "Create a forge connection, writing its credential through to the secret store",
    request_body = CreateConnectionRequest,
    responses(
        (status = 201, body = CreatedConnectionDto),
        (status = 400, description = "unknown kind, non-creatable kind, a malformed base URL, or a missing or reserved org"),
        (status = 403, description = "requires Administer on the org; a new org needs a global admin"),
        (status = 404, description = "no connection registry or secret store wired"),
        (status = 409, description = "the org already has a connection to that forge and base URL")
    )
)]
async fn create_connection(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateConnectionRequest>,
) -> Result<(StatusCode, Json<CreatedConnectionDto>), ApiError> {
    let (caller, global) = connection_caller(&st, &headers).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    // The Org it serves (git-bug 19b0a45). An admin of that Org may add it;
    // an Org that does not exist yet needs a global admin, as the first
    // connection of a fresh install always has.
    let org = req.org.trim().to_string();
    validate_org_name(&org)?;
    if !global {
        let exists = connections
            .list_orgs()
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?
            .contains(&org);
        let administers = caller
            .may(
                &st,
                Action::Administer,
                &scarab_identity::Scope::Org(org.clone()),
            )
            .await?;
        if !exists || !administers {
            return Err(ApiError::Forbidden);
        }
    }
    // No secret store means no write-through target. Refusing is the only honest
    // answer: a connection row with an unresolvable credential is a row that
    // cannot serve a single call.
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;

    let kind = scarab_forge::ForgeKind::from_str_token(req.kind.trim())
        .ok_or_else(|| ApiError::BadRequest(format!("unknown forge kind `{}`", req.kind)))?;
    // GitHub's registration IS the App installation (ADR-0060 part C) — Scarab
    // cannot install an App, so a row created here would be a connection to an
    // installation that may not exist. Say so instead of accepting a lie.
    if kind == scarab_forge::ForgeKind::GitHub {
        return Err(ApiError::BadRequest(
            "GitHub connections register themselves when the Scarab App is installed — \
             install it on the account instead of creating a connection here"
                .into(),
        ));
    }
    let base_url = req.base_url.trim().trim_end_matches('/').to_string();
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return Err(ApiError::BadRequest(
            "base_url must be an http(s) URL, e.g. https://codeberg.org".into(),
        ));
    }
    if req.credential.trim().is_empty() {
        return Err(ApiError::BadRequest("credential is required".into()));
    }

    // One connection per (org, kind, base URL). Two rows for one host in one
    // Org would each carry their own credential and each claim to serve it —
    // an ambiguity with no upside, and the shape an accidental double-submit
    // produces. Two Orgs on one host each have their own (git-bug 19b0a45).
    let existing = connections
        .list_connections()
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    if let Some(dupe) = existing.iter().find(|c| {
        c.kind == kind && c.base_url == base_url && c.org.as_deref() == Some(org.as_str())
    }) {
        return Err(ApiError::Conflict(format!(
            "connection `{}` already serves {base_url} for org `{org}`",
            dupe.id
        )));
    }

    let (id, credential_ref) = mint_connection_ids(kind);
    secrets
        .put(
            &scarab_secrets::SecretScope::Org {
                org: FORGE_CREDENTIALS_ORG.to_string(),
            },
            scarab_secrets::Secret {
                key: credential_ref.clone(),
                value: req.credential.trim().as_bytes().to_vec(),
            },
        )
        .await
        .map_err(secret_err)?;
    connections
        .put_connection(&scarab_forge::ForgeConnection {
            id: id.clone(),
            kind,
            base_url,
            credential_ref: credential_ref.clone(),
            org: Some(org),
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    Ok((
        StatusCode::CREATED,
        Json(CreatedConnectionDto { id, credential_ref }),
    ))
}

/// `PUT /v1/connections/{id}/org` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct AssignConnectionOrgRequest {
    /// The Org the connection is to serve: the forge owner whose
    /// repositories it binds.
    pub org: String,
}

/// `PUT /v1/connections/{id}/org` result.
#[derive(Debug, Serialize, ToSchema)]
pub struct ConnectionOrgDto {
    pub id: String,
    pub org: String,
}

/// Assign a connection to an Org (git-bug 19b0a45): a global admin's
/// explicit act, the only way an unassigned connection gets an Org other
/// than its installation delivery.
///
/// Refused (409, with the reason) when a repo bound through the connection
/// is not the Org's, or when an Org of that name already exists and is
/// served by another forge or host, or by no connection at all: the same
/// rule the installation delivery applies.
#[utoipa::path(
    put,
    path = "/v1/connections/{id}/org",
    summary = "Assign a forge connection to an org (global admins)",
    params(("id" = String, Path, description = "connection id")),
    request_body = AssignConnectionOrgRequest,
    responses(
        (status = 200, body = ConnectionOrgDto),
        (status = 400, description = "not an org name: empty, longer than 100 characters, containing `/`, spaces or control characters, `.` or `..`, `_`-prefixed, or one of the reserved names `settings`, `orgs`, `account`, `security`"),
        (status = 403, description = "requires a global admin"),
        (status = 404, description = "no such connection, or no registry wired"),
        (status = 409, description = "a bound repo is not the org's, the org is served by another forge or by no connection, or the connection is managed by configuration")
    )
)]
async fn assign_connection_org(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<AssignConnectionOrgRequest>,
) -> Result<Json<ConnectionOrgDto>, ApiError> {
    let caller = authenticate(&st, &headers, Action::Administer).await?;
    if !caller.may_globally(Action::Administer) {
        return Err(ApiError::Forbidden);
    }
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    let conn = connections
        .get_connection(&id)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .ok_or(ApiError::NotFound)?;
    deny_if_config_owned(connections, &id, "the org it serves").await?;
    let org = req.org.trim().to_string();
    validate_org_name(&org)?;
    if conn.org.as_deref() != Some(org.as_str()) {
        // Decided and written under the store's hold on the connection and
        // the Org, so a concurrent assign or bind cannot slip in between.
        let outcome = connections
            .assign_connection_org(&id, &org, &|view| admin_assign_refusal(view, &org))
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
        if let Err(reason) = outcome {
            return Err(ApiError::Conflict(format!(
                "connection `{id}` cannot serve org `{org}`: {reason}"
            )));
        }
    }
    Ok(Json(ConnectionOrgDto { id, org }))
}

/// Query for [`delete_connection`]: the acknowledgement that removing a
/// connection removes the Projects it serves.
#[derive(Debug, Deserialize, ToSchema)]
pub struct DeleteConnectionQuery {
    /// Confirm that the connection's repo bindings — i.e. its **Projects**, and
    /// the Environments, secrets and RBAC hanging off them — go with it.
    /// Without it, a connection that still has bindings is refused.
    #[serde(default)]
    pub unbind_repos: bool,
}

/// Delete a forge connection (ADR-0060 part D) and, when it is no longer
/// referenced, its write-through credential.
///
/// Two deliberate safeties:
///
///  1. **Bound repos block the delete** unless `unbind_repos=true`. A Project
///     *is* a repo binding, so deleting a connection deletes
///     governance — the same reasoning that stops `resync` from ever unbinding.
///     A one-word query parameter is cheap; a silently deleted Environment is
///     not recoverable from the UI.
///  2. **A shared credential survives.** Every GitHub App installation points at
///     the one `github-app` handle, so deleting one installation must not pull
///     the material out from under the others. The secret is removed only when
///     no remaining connection references that handle.
#[utoipa::path(
    delete,
    path = "/v1/connections/{id}",
    summary = "Delete a forge connection and its unreferenced credential",
    params(
        ("id" = String, Path, description = "connection id"),
        ("unbind_repos" = Option<bool>, Query, description = "acknowledge that the connection's Projects go with it")
    ),
    responses(
        (status = 204, description = "connection deleted"),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or no registry wired"),
        (status = 409, description = "the connection still has bound repos (Projects), or holds a repo of another org")
    )
)]
async fn delete_connection(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<DeleteConnectionQuery>,
) -> Result<StatusCode, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    deny_if_config_owned(connections, &id, "the connection itself").await?;

    let bound = connections
        .repos_of(&id)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    // A connection that serves an Org takes only that Org's Projects with
    // it. A binding of another owner (left by an old re-sync, or by a
    // config whose `org:` changed) is not its admins' to remove: unbinding
    // it would delete another Org's Project (git-bug 19b0a45).
    if let Some(org) = conn.org.as_deref() {
        let mut foreign = Vec::new();
        for repo in &bound {
            let homed = connections
                .resolve(repo)
                .await
                .map_err(|e| ApiError::BadRequest(e.to_string()))?
                .map(|r| r.org);
            if repo.owner != org || homed.as_deref().is_some_and(|h| h != org) {
                foreign.push(format!("{}/{}", repo.owner, repo.name));
            }
        }
        if !foreign.is_empty() {
            return Err(ApiError::Conflict(format!(
                "connection `{id}` serves org `{org}` but also holds {} of another org: {}. \
                 It cannot be removed while it does. Move them first: their own org re-syncs \
                 or adds them on its connection",
                foreign.len(),
                foreign.join(", ")
            )));
        }
    }
    if !bound.is_empty() && !q.unbind_repos {
        let names: Vec<String> = bound
            .iter()
            .map(|r| format!("{}/{}", r.owner, r.name))
            .collect();
        return Err(ApiError::Conflict(format!(
            "connection `{id}` still serves {} project(s): {} — pass unbind_repos=true to remove them with it",
            names.len(),
            names.join(", ")
        )));
    }

    connections
        .delete_connection(&id)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    // The credential outlives the row only if something else still points at
    // it — any connection, in any Org: the App credential is shared.
    if let Some(secrets) = st.secrets.as_ref() {
        let still_referenced = connections
            .list_connections()
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?
            .iter()
            .any(|c| c.credential_ref == conn.credential_ref);
        if !still_referenced {
            secrets
                .delete(
                    &scarab_secrets::SecretScope::Org {
                        org: FORGE_CREDENTIALS_ORG.to_string(),
                    },
                    &conn.credential_ref,
                )
                .await
                .map_err(secret_err)?;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/connections/{id}/available-repos`: what the connection's credential
/// reaches, and which of those Scarab already governs.
#[derive(Debug, Serialize, ToSchema)]
pub struct AvailableRepoDto {
    pub owner: String,
    pub name: String,
    /// Already a Project on this connection — the bind form renders it as done
    /// rather than offering a no-op that silently re-homes a live binding.
    pub bound: bool,
}

/// `POST /v1/connections/{id}/repos` body: the repo to bring under governance.
#[derive(Debug, Deserialize, ToSchema)]
pub struct BindRepoRequest {
    pub owner: String,
    pub name: String,
    /// Also create the forge-side webhook, so a push actually reaches Scarab.
    /// Defaults to **true**: a bound repo with no hook is a Project that silently
    /// never builds, which is not a state anyone asks for on purpose.
    #[serde(default = "default_true")]
    pub register_webhook: bool,
}

fn default_true() -> bool {
    true
}

/// The outcome of binding a repo: the Project it created, and what happened to
/// the webhook.
#[derive(Debug, Serialize, ToSchema)]
pub struct BindRepoResultDto {
    /// The governed Project's natural key — `(owner, name)` in v1 (1 Project : 1
    /// RepoRef), the same mapping every bind uses.
    pub org: String,
    pub project: String,
    /// Did a forge-side webhook get registered (or already exist)?
    pub webhook_registered: bool,
    /// Why it did not, when it did not. The binding still stands — see the
    /// handler's note on why a hook failure is reported rather than rolled back.
    pub webhook_error: Option<String>,
}

/// The repos a connection's credential can reach (ADR-0060) — the **pick-list**
/// the bind form offers instead of asking an admin to type `owner/name` and get
/// it right.
///
/// The forge is the authority on what a connection covers, so this is a live
/// call, not a cached view. An adapter that cannot enumerate answers 501 rather
/// than an empty list: "I cannot look" and "there is nothing there" must not read
/// the same, or an admin concludes their token is scoped wrong.
#[utoipa::path(
    get,
    path = "/v1/connections/{id}/available-repos",
    summary = "Repos this connection's credential can reach, for the bind pick-list",
    params(("id" = String, Path, description = "connection id")),
    responses(
        (status = 200, body = [AvailableRepoDto]),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or no registry/forge wired"),
        (status = 501, description = "this forge adapter cannot enumerate repos")
    )
)]
async fn available_repos(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<AvailableRepoDto>>, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    let forge = connection_adapter(&st, &conn).await?;

    let reported = match forge.list_accessible_repos().await {
        Ok(repos) => repos,
        Err(scarab_forge::ForgeError::Unsupported(what)) => {
            return Err(ApiError::NotImplemented(format!(
                "{} cannot enumerate repos ({what})",
                conn.kind.as_str()
            )))
        }
        Err(e) => return Err(ApiError::BadRequest(e.to_string())),
    };
    let bound: std::collections::BTreeSet<scarab_forge::RepoRef> = connections
        .repos_of(&id)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .into_iter()
        .collect();
    // Listed as the forge reports them. Only those owned by the connection's
    // Org can be bound through it (git-bug 19b0a45); the bind says so.
    let mut out: Vec<AvailableRepoDto> = reported
        .into_iter()
        .map(|repo| AvailableRepoDto {
            bound: bound.contains(&repo),
            owner: repo.owner,
            name: repo.name,
        })
        .collect();
    out.sort_by(|a, b| (&a.owner, &a.name).cmp(&(&b.owner, &b.name)));
    Ok(Json(out))
}

/// `GET /v1/orgs/{org}/repos` query: a page of the org's repositories.
#[derive(Debug, Deserialize)]
pub struct OrgReposQuery {
    /// 1-based page number (default 1).
    pub page: Option<u32>,
    /// Repositories per page (default [`DEFAULT_ORG_REPOS_PER_PAGE`], at most
    /// [`MAX_ORG_REPOS_PER_PAGE`]).
    pub per_page: Option<u32>,
    /// Only repositories whose name contains this text, ignoring case.
    pub q: Option<String>,
    /// Only repositories of this connection: enabled through it, or, when
    /// not enabled, reached through it. Only its forge is asked.
    pub connection: Option<String>,
}

/// Default page size for `GET /v1/orgs/{org}/repos`.
const DEFAULT_ORG_REPOS_PER_PAGE: u32 = 25;
/// Upper bound on its page size.
const MAX_ORG_REPOS_PER_PAGE: u32 = 100;

/// One repository of an org: enabled (a Project, bound through a connection)
/// or reachable through one of the org's connections and not enabled.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgRepoDto {
    pub owner: String,
    pub name: String,
    /// Is it a Project? Enabling binds it; disabling unbinds it.
    pub enabled: bool,
    /// The Project's name when enabled (the repo name).
    pub project: Option<String>,
    /// For an enabled repo: unix-ms since when its connection has not
    /// reached it (the GitHub App's installation stopped covering it), or
    /// `null`. Disable is the only way to remove it.
    pub unreachable_since: Option<i64>,
    /// The connection it is bound through when enabled, else the one that
    /// reaches it: the `{id}` of the bind and unbind endpoints.
    pub connection_id: String,
    /// That connection's forge kind: `github` | `forgejo`.
    pub kind: String,
    /// The repository's page on the forge.
    pub repo_url: String,
    /// May the caller enable or disable it here? Needs Administer on the
    /// connection's org, and a connection not managed by configuration.
    pub can_change: bool,
}

/// A connection of the org that could not list its repositories, and why.
#[derive(Debug, Serialize, ToSchema)]
pub struct UnlistedConnectionDto {
    pub connection_id: String,
    pub reason: String,
}

/// `GET /v1/orgs/{org}/repos` response: one page of the org's repositories.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgReposPageDto {
    /// This page, sorted by name.
    pub repos: Vec<OrgRepoDto>,
    /// How many repositories match the query, across every page.
    pub total: usize,
    /// How many of the org's repositories are enabled, whatever the query.
    pub enabled_total: usize,
    pub page: u32,
    pub per_page: u32,
    /// Does the caller administer the org?
    pub can_administer: bool,
    /// Connections whose repositories could not be listed. Their enabled
    /// repositories are still in the list; the ones not enabled are not.
    pub unlisted: Vec<UnlistedConnectionDto>,
}

/// The repositories of an org, one page at a time: every enabled one (a
/// Project) and every one the org's connections reach that is not enabled.
///
/// Enabling a repository is opt-in, so this is the list an admin enables
/// from (`POST /v1/connections/{id}/repos`) and disables from (`DELETE
/// /v1/connections/{id}/repos/{owner}/{name}`). The forge is asked live, as
/// the bind pick-list is (`…/available-repos`); no list of
/// available repositories is stored. The forge port returns a connection's
/// whole list, so the server pages the merged result.
///
/// Read on the org may list it; `can_change` says per row whether the caller
/// may also act on it.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/repos",
    summary = "An org's repositories, enabled and not, one page at a time",
    params(
        ("org" = String, Path, description = "org"),
        ("page" = Option<u32>, Query, description = "1-based page (default 1)"),
        ("per_page" = Option<u32>, Query, description = "repositories per page (default 25, max 100)"),
        ("q" = Option<String>, Query, description = "only names containing this text, ignoring case"),
        ("connection" = Option<String>, Query, description = "only repositories of this connection id")
    ),
    responses(
        (status = 200, body = OrgReposPageDto),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "no connection registry wired")
    )
)]
async fn org_repos(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(q): Query<OrgReposQuery>,
) -> Result<Json<OrgReposPageDto>, ApiError> {
    let caller = authenticate(&st, &headers, Action::Read).await?;
    let scope = scarab_identity::Scope::Org(org.clone());
    if !caller.may_globally(Action::Read) && !caller.may(&st, Action::Read, &scope).await? {
        return Err(ApiError::Forbidden);
    }
    let global_admin = caller.may_globally(Action::Administer);
    let can_administer = global_admin || caller.may(&st, Action::Administer, &scope).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    let registry = |e: scarab_forge::RegistryError| ApiError::BadRequest(e.to_string());
    let config_owned: std::collections::BTreeSet<String> = connections
        .config_owned_connection_ids()
        .await
        .map_err(registry)?
        .into_iter()
        .collect();

    // May the caller bind and unbind through `conn` for this org? The same
    // rule the bind and unbind endpoints apply, so a row never offers an
    // action that answers 403, 404 or 409.
    let mut may_change: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let all = connections.list_connections().await.map_err(registry)?;
    for conn in &all {
        let ok = can_administer
            && !config_owned.contains(&conn.id)
            && conn.org.as_deref().is_none_or(|o| o == org)
            && may_administer_connection(&st, &caller, global_admin, conn).await?;
        may_change.insert(conn.id.clone(), ok);
    }

    // Keyed by (name, owner): sorted by name, one row per repository.
    let mut rows: std::collections::BTreeMap<(String, String), OrgRepoDto> =
        std::collections::BTreeMap::new();
    // Every Project homed in this org, whichever connection it is bound through.
    for conn in &all {
        for repo in connections.repos_of(&conn.id).await.map_err(registry)? {
            let Some(resolved) = connections.resolve(&repo).await.map_err(registry)? else {
                continue;
            };
            if resolved.org != org {
                continue;
            }
            rows.insert(
                (repo.name.clone(), repo.owner.clone()),
                OrgRepoDto {
                    repo_url: web_repo_url(conn.kind, &conn.base_url, &repo.owner, &repo.name),
                    owner: repo.owner,
                    name: repo.name,
                    enabled: true,
                    project: Some(resolved.project),
                    unreachable_since: resolved.unreachable_since,
                    connection_id: conn.id.clone(),
                    kind: conn.kind.as_str().to_string(),
                    can_change: may_change.get(&conn.id).copied().unwrap_or(false),
                },
            );
        }
    }
    let enabled_total = rows.len();

    // What each connection serving the org reaches, owned by the org: only
    // those can be bound through it (git-bug 19b0a45).
    let mut unlisted = Vec::new();
    // With `?connection=`, only that connection's forge is asked.
    let only = q.connection.as_deref();
    for conn in all
        .iter()
        .filter(|c| c.org.as_deref() == Some(org.as_str()) && only.is_none_or(|id| c.id == id))
    {
        let reported = match connection_adapter(&st, conn).await {
            Ok(forge) => forge.list_accessible_repos().await,
            Err(_) => Err(scarab_forge::ForgeError::Api(
                "no forge adapter is wired for this connection".into(),
            )),
        };
        let reported = match reported {
            Ok(repos) => repos,
            Err(scarab_forge::ForgeError::Unsupported(_)) => {
                unlisted.push(UnlistedConnectionDto {
                    connection_id: conn.id.clone(),
                    reason: format!(
                        "{} cannot list its repositories, so only the enabled ones are listed",
                        conn.kind.as_str()
                    ),
                });
                continue;
            }
            Err(e) => {
                unlisted.push(UnlistedConnectionDto {
                    connection_id: conn.id.clone(),
                    reason: e.to_string(),
                });
                continue;
            }
        };
        for repo in reported.into_iter().filter(|r| r.owner == org) {
            rows.entry((repo.name.clone(), repo.owner.clone()))
                .or_insert_with(|| OrgRepoDto {
                    repo_url: web_repo_url(conn.kind, &conn.base_url, &repo.owner, &repo.name),
                    owner: repo.owner,
                    name: repo.name,
                    enabled: false,
                    project: None,
                    unreachable_since: None,
                    connection_id: conn.id.clone(),
                    kind: conn.kind.as_str().to_string(),
                    can_change: may_change.get(&conn.id).copied().unwrap_or(false),
                });
        }
    }

    let needle =
        q.q.as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_lowercase);
    let matching: Vec<OrgRepoDto> = rows
        .into_values()
        .filter(|r| {
            only.is_none_or(|id| r.connection_id == id)
                && needle
                    .as_deref()
                    .is_none_or(|n| r.name.to_lowercase().contains(n))
        })
        .collect();
    let total = matching.len();
    let per_page = q
        .per_page
        .unwrap_or(DEFAULT_ORG_REPOS_PER_PAGE)
        .clamp(1, MAX_ORG_REPOS_PER_PAGE);
    let page = q.page.unwrap_or(1).max(1);
    let skip = (page as usize - 1).saturating_mul(per_page as usize);
    let repos = matching
        .into_iter()
        .skip(skip)
        .take(per_page as usize)
        .collect();
    Ok(Json(OrgReposPageDto {
        repos,
        total,
        enabled_total,
        page,
        per_page,
        can_administer,
        unlisted,
    }))
}

/// Bind a repo to this connection — **which is how a Project comes into being**
/// (ADR-0060 part C).
///
/// There is no `projects` table: a Project *is* a `forge_repos` binding,
/// so this endpoint is the repo→Project onboarding flow — "Enable"
/// on the org's repositories page — for every forge. After it, the repo appears on `GET /v1/repos`, can hold
/// Environments and secrets, and its pushes resolve to a tenant. A GitHub
/// installation makes its repos available but binds none of them, so this is
/// the GitHub path too.
///
/// Registration is attempted **after** the binding lands and its failure is
/// *reported, not rolled back*: the binding is the durable governance fact, a
/// hook is a remote side effect on a system that may be momentarily unreachable,
/// and unbinding on a failed hook call would delete a Project an admin just
/// asked for. `POST …/repos/{owner}/{name}/webhook` retries.
#[utoipa::path(
    post,
    path = "/v1/connections/{id}/repos",
    summary = "Bind a repo to a connection, creating its Project, and register its webhook",
    params(("id" = String, Path, description = "connection id")),
    request_body = BindRepoRequest,
    responses(
        (status = 200, body = BindRepoResultDto),
        (status = 400, description = "missing owner/name, or a repo not owned by the connection's org"),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or no registry wired"),
        (status = 409, description = "the repo is already bound to a different connection")
    )
)]
async fn bind_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<BindRepoRequest>,
) -> Result<Json<BindRepoResultDto>, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    deny_if_config_owned(connections, &id, "its set of repositories").await?;
    let repo = scarab_forge::RepoRef {
        owner: req.owner.trim().to_string(),
        name: req.name.trim().to_string(),
    };
    if repo.owner.is_empty() || repo.name.is_empty() {
        return Err(ApiError::BadRequest("owner and name are required".into()));
    }
    refuse_reserved_org(&repo.owner, "own a bound repo")?;
    // A connection binds only its own Org's repos (git-bug 19b0a45): the
    // Project lands in the Org named by the repo's owner, and that must be
    // the Org whose admin is acting.
    if let Some(org) = conn.org.as_deref() {
        if repo.owner != org {
            return Err(ApiError::BadRequest(format!(
                "connection `{id}` serves org `{org}`; `{}/{}` is owned by `{}`, so it cannot \
                 be bound through it",
                repo.owner, repo.name, repo.owner
            )));
        }
    }

    // `bind_repo` upserts, so re-binding a repo owned by ANOTHER connection would
    // silently re-home a live Project onto a different forge account. A v1
    // `RepoRef` is globally unique across connections (ADR-0046), so this is a
    // conflict, not a move — except off a connection that does not serve
    // the repo's owner (unassigned, or another Org's), the one move the
    // registry allows (git-bug 19b0a45), which is how a repo leaves a legacy
    // connection for its own Org's. The registry checks the same rule in the
    // write itself, so a concurrent bind is refused too.
    if let Some(existing) = connections
        .resolve(&repo)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
    {
        if existing.connection.id != id
            && existing.connection.org.as_deref() == Some(repo.owner.as_str())
        {
            return Err(ApiError::Conflict(format!(
                "{}/{} is already bound to connection `{}`; unbind it there first",
                repo.owner, repo.name, existing.connection.id
            )));
        }
    }

    // Project name = repo name, org = repo owner — the mapping every bind uses
    // (and that GitHub installations used when they bound repos), so a Project
    // bound here is indistinguishable from an older auto-registered one.
    connections
        .bind_repo(&id, &repo, &repo.owner, &repo.name)
        .await
        .map_err(|e| match e {
            scarab_forge::RegistryError::BoundElsewhere { .. } => ApiError::Conflict(e.to_string()),
            e => ApiError::BadRequest(e.to_string()),
        })?;
    let (webhook_registered, webhook_error) = if req.register_webhook {
        match try_register_webhook(&st, &conn, &repo).await {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e)),
        }
    } else {
        (false, None)
    };
    Ok(Json(BindRepoResultDto {
        org: repo.owner,
        project: repo.name,
        webhook_registered,
        webhook_error,
    }))
}

/// Register the forge-side webhook for `repo` on `conn`, returning the failure as
/// a human string. Idempotent by adapter contract (Forgejo replaces a hook that
/// already points at the same callback URL, so it carries the current secret);
/// a documented no-op on GitHub, where
/// the App receives every installation's events on one endpoint.
async fn try_register_webhook(
    st: &AppState,
    conn: &scarab_forge::ForgeConnection,
    repo: &scarab_forge::RepoRef,
) -> Result<(), String> {
    let forge = connection_adapter(st, conn)
        .await
        .map_err(|_| "no forge adapter is wired for this connection".to_string())?;
    let callback = forge_webhook_url(&st.public_url, conn.kind);
    if is_loopback_callback(&callback) {
        tracing::warn!(
            callback = %callback,
            repo = %format!("{}/{}", repo.owner, repo.name),
            "registering a webhook whose callback is loopback: only a forge on \
             this host can ever deliver to it. Set SCARAB_PUBLIC_URL to the URL \
             the forge reaches Scarab on."
        );
    }
    forge
        .register_webhook(repo, &callback)
        .await
        .map_err(|e| e.to_string())
}

/// Register (or re-register) a bound repo's webhook — the retry for the one step
/// of onboarding that depends on the forge being reachable *right now*.
///
/// Only for a repo this connection already governs: registering a hook that
/// points at Scarab for a repo Scarab has no Project for would produce deliveries
/// that resolve to nothing.
#[utoipa::path(
    post,
    path = "/v1/connections/{id}/repos/{owner}/{name}/webhook",
    summary = "Register the forge-side webhook for a bound repo",
    params(
        ("id" = String, Path, description = "connection id"),
        ("owner" = String, Path, description = "repo owner"),
        ("name" = String, Path, description = "repo name")
    ),
    responses(
        (status = 200, body = BindRepoResultDto),
        (status = 400, description = "the forge rejected the registration"),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or the repo is not bound to it")
    )
)]
async fn register_repo_webhook(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, owner, name)): Path<(String, String, String)>,
) -> Result<Json<BindRepoResultDto>, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    deny_if_config_owned(
        connections,
        &id,
        "webhook registration for its repositories",
    )
    .await?;
    let repo = scarab_forge::RepoRef { owner, name };
    let resolved = connections
        .resolve(&repo)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .filter(|r| r.connection.id == id)
        .ok_or(ApiError::NotFound)?;

    try_register_webhook(&st, &conn, &repo)
        .await
        .map_err(ApiError::BadRequest)?;
    Ok(Json(BindRepoResultDto {
        org: resolved.org,
        project: resolved.project,
        webhook_registered: true,
        webhook_error: None,
    }))
}

/// Unbind a repo — **which removes its Project** (ADR-0060 part C).
///
/// The inverse of the bind above, and destructive in the same measure: the
/// binding is the Project, so its Environments, scoped secrets and RBAC go with
/// it. That is why re-sync never does this on a forge's say-so and why this is an
/// explicit, human-addressed endpoint. It is permanent: no installation delivery
/// or re-sync binds the repo again; only another explicit bind does.
///
/// The forge-side webhook is deliberately **left in place**. Deleting hooks is
/// not in the forge port (it exposes registration only), and a stale hook is
/// harmless: an unbound repo's deliveries resolve to nothing and are dropped.
#[utoipa::path(
    delete,
    path = "/v1/connections/{id}/repos/{owner}/{name}",
    summary = "Unbind a repo from a connection, removing its Project",
    params(
        ("id" = String, Path, description = "connection id"),
        ("owner" = String, Path, description = "repo owner"),
        ("name" = String, Path, description = "repo name")
    ),
    responses(
        (status = 204, description = "repo unbound"),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or the repo is not bound to it")
    )
)]
async fn unbind_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, owner, name)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    deny_if_config_owned(connections, &id, "its set of repositories").await?;
    let repo = scarab_forge::RepoRef { owner, name };
    // A connection that serves an Org governs that Org's repos only
    // (git-bug 19b0a45): another owner's binding on it is not its admin's
    // to remove, whatever the row says.
    if conn.org.as_deref().is_some_and(|org| org != repo.owner) {
        return Err(ApiError::NotFound);
    }
    // 404 rather than a silent 204 for a repo this connection does not govern: an
    // unbind aimed at the wrong connection must not read as "already gone".
    connections
        .resolve(&repo)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .filter(|r| r.connection.id == id)
        .ok_or(ApiError::NotFound)?;
    connections
        .unbind_repo(&id, &repo)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Resolve a [`scarab_forge::ForgeConnection`]'s credential material at
/// use-time (ADR-0046): the bytes an adapter authenticates with, fetched from
/// `SecretProvider` under the reserved [`FORGE_CREDENTIALS_ORG`] scope by the
/// connection's `credential_ref` handle.
/// Refuse a write to a connection that **configuration owns** (ADR-0060 part D).
///
/// A config-declared connection is authoritative and read-only in-product: its
/// `base_url`, credential and repo bindings are whatever the `connections:` block
/// says at boot. A UI write here would either be reverted on the next deploy or
/// silently diverge from the source of truth — the config-vs-DB dual-write drift
/// part D exists to prevent. So the answer is 409 plus *where the change belongs*,
/// not a quiet no-op.
///
/// Read paths (`GET`, `available-repos`) stay open: seeing a config-owned
/// connection is exactly how an admin confirms the deploy took effect.
async fn deny_if_config_owned(
    connections: &Arc<dyn scarab_forge::ForgeConnectionStore>,
    id: &str,
    what: &str,
) -> Result<(), ApiError> {
    if connections_config::is_config_owned(connections.as_ref(), id)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
    {
        return Err(ApiError::Conflict(format!(
            "connection `{id}` is managed by configuration (ADR-0060 part D) — {what} is \
             declared in the `connections:` block. Change it there and redeploy."
        )));
    }
    Ok(())
}

pub async fn connection_credential(
    secrets: &dyn scarab_secrets::SecretProvider,
    conn: &scarab_forge::ForgeConnection,
) -> Result<Vec<u8>, scarab_secrets::SecretError> {
    let scope = scarab_secrets::SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.to_string(),
    };
    Ok(secrets.get(&scope, &conn.credential_ref).await?.value)
}

/// Resolve a step's scoped secrets and prepare them for injection (ADR-0014,
/// 0013): fetch each `key` at `scope` from `provider` and return the values
/// as `(key, value)` pairs, the value bytes as stored. The executor writes
/// each one as a file under `/scarab/secrets/`. The value ledger records
/// them from the launch spec before the executor writes them, so the log
/// pipeline redacts them (git-bug 2d78464).
pub async fn resolve_step_secrets(
    provider: &dyn scarab_secrets::SecretProvider,
    scope: &scarab_secrets::SecretScope,
    keys: &[String],
    locked_out: bool,
) -> Result<Vec<(String, Vec<u8>)>, scarab_secrets::SecretError> {
    // Fork-PR lockout (ADR-0015): untrusted runs get NO secrets, so we never
    // even read them from the provider.
    if locked_out {
        return Ok(Vec::new());
    }
    let mut env = Vec::with_capacity(keys.len());
    for key in keys {
        // `resolve` (not `get`) so an env-scoped run inherits repo/org secrets
        // (ADR-0037); the exact scope is tried first, so exact hits are unchanged.
        let secret = provider.resolve(scope, key).await?;
        env.push((key.clone(), secret.value));
    }
    Ok(env)
}

/// The JWKS a cloud fetches to verify Scarab-issued OIDC tokens (ADR-0015).
#[utoipa::path(get, path = "/.well-known/jwks.json", summary = "OIDC issuer JWKS", responses((status = 200, description = "the signing keys"), (status = 404, description = "issuer disabled")))]
async fn jwks(State(st): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let issuer = st.oidc.as_ref().ok_or(ApiError::NotFound)?;
    Ok(Json(issuer.jwks()))
}

/// The OIDC discovery document.
#[utoipa::path(get, path = "/.well-known/openid-configuration", summary = "OIDC discovery", responses((status = 200, description = "the discovery document"), (status = 404, description = "issuer disabled")))]
async fn openid_configuration(
    State(st): State<AppState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let issuer = st.oidc.as_ref().ok_or(ApiError::NotFound)?;
    Ok(Json(issuer.discovery()))
}

/// The security posture for a run triggered by `event` (ADR-0015, 0005). An
/// untrusted fork PR is locked out of secrets and its OIDC subject environment
/// is downgraded to `none`, so its token can never assume a real environment's
/// cloud role; trusted events keep their `target_env`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkPolicy {
    pub secrets_locked_out: bool,
    pub oidc_env: String,
}

pub fn fork_policy(event: &scarab_forge::Event, target_env: &str) -> ForkPolicy {
    if event.is_fork_code() {
        ForkPolicy {
            secrets_locked_out: true,
            oidc_env: "none".to_string(),
        }
    } else {
        ForkPolicy {
            secrets_locked_out: false,
            oidc_env: target_env.to_string(),
        }
    }
}

/// `GET /metrics` (ADR-0053): Prometheus text exposition of the key gauges —
/// runs by status and outbox backlog, read live from the durable store on
/// each scrape (pull-model, always consistent, no in-process drift) — plus the
/// process-lifetime counters from [`crate::metrics`] for failures the store
/// cannot distinguish after the fact.
#[utoipa::path(get, path = "/metrics", summary = "Prometheus gauges", responses((status = 200, description = "Prometheus text exposition")))]
async fn metrics(State(st): State<AppState>) -> Result<Response, ApiError> {
    let mut out = String::new();
    out.push_str(
        "# HELP scarab_runs Current run count by status.
# TYPE scarab_runs gauge
",
    );
    for (status, n) in st.db.run_status_counts().await? {
        out.push_str(&format!(
            "scarab_runs{{status=\"{status}\"}} {n}
"
        ));
    }
    out.push_str(
        "# HELP scarab_outbox_depth Undispatched outbox messages.
# TYPE scarab_outbox_depth gauge
",
    );
    out.push_str(&format!(
        "scarab_outbox_depth {}
",
        st.db.outbox_depth().await?
    ));
    // Process-lifetime counters for failures that leave no distinguishing state
    // in the store — a rejected commit-status post looks like an untried one
    // (ba921db). See `crate::metrics`.
    crate::metrics::render(&mut out);
    let mut resp = out.into_response();
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/plain; version=0.0.4"),
    );
    Ok(resp)
}

/// `GET /readyz` (ADR-0053): readiness = can this replica actually serve —
/// DB and object store reachable. Distinct from `/healthz` (liveness =
/// process up): a server with a dead DB must leave rotation, not restart.
#[utoipa::path(get, path = "/readyz", summary = "Readiness: DB + object store reachable", responses((status = 200, description = "ready"), (status = 503, description = "a dependency is unreachable")))]
async fn readyz(State(st): State<AppState>) -> Response {
    if let Err(e) = st.db.run_status_counts().await {
        return (StatusCode::SERVICE_UNAVAILABLE, format!("db: {e}")).into_response();
    }
    if let Some(store) = &st.artifact_store {
        // NotFound = reachable; only a backend error is unready.
        if let Err(scarab_storage::StorageError::Backend(e)) = store.get("readyz/probe").await {
            return (StatusCode::SERVICE_UNAVAILABLE, format!("store: {e}")).into_response();
        }
    }
    "ready".into_response()
}

/// Request-id middleware (ADR-0053): every response carries `x-request-id`
/// (honoring an inbound one), and a tracing span correlates the logs.
pub async fn request_id_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let span = tracing::info_span!("request", request_id = %id, method = %req.method(), path = %req.uri().path());
    // Entered on each poll only, not through a `span.enter()` guard held
    // across the await. A held guard keeps the span on the worker thread's
    // span stack while the request waits; the request can finish on another
    // worker, and the next span made on the first worker then takes the
    // closed span as its parent, which panics in tracing-subscriber's
    // registry ("tried to clone a span that already closed").
    let mut resp = tracing::Instrument::instrument(next.run(req), span).await;
    if let Ok(v) = axum::http::HeaderValue::from_str(&id) {
        resp.headers_mut().insert("x-request-id", v);
    }
    resp
}

#[utoipa::path(get, path = "/healthz", summary = "Liveness: process up", responses((status = 200, description = "alive")))]
async fn healthz() -> &'static str {
    "ok"
}

/// `GET /livez` (git-bug afa9f07): `/healthz`, and also 503 when this
/// replica's converged driver has made no progress for its stalled-after
/// limit (`SCARAB_DRIVER_STALLED_AFTER_SECS`, default 90 seconds), whether
/// or not it holds the scheduler lease. Runs then wait with nothing logged,
/// or a replica waiting to take over could not, and a restart is what
/// clears it, so the chart's liveness probe asks here. No database call: a
/// database that answers with errors does not fail it.
#[utoipa::path(get, path = "/livez", summary = "Liveness: process up and its scheduler driver not stalled", responses((status = 200, description = "alive"), (status = 503, description = "this replica's scheduler driver has made no progress for its stalled-after limit (default 90 seconds)")))]
async fn livez(State(st): State<AppState>) -> Response {
    if let Some(driver) = &st.driver_health {
        if let Some(why) = driver.stalled(driver.stalled_after()) {
            tracing::warn!(why = %why, "/livez: the scheduler driver is stalled");
            return (StatusCode::SERVICE_UNAVAILABLE, why).into_response();
        }
    }
    (StatusCode::OK, "ok").into_response()
}

/// Serve the generated OpenAPI document.
#[allow(clippy::unused_async)]
async fn openapi() -> Json<utoipa::openapi::OpenApi> {
    Json(ApiDoc::openapi())
}

/// The curated operation groups carried by the spec, in sidebar display order.
///
/// The doc renderer (`starlight-openapi`) builds a page per operation and groups
/// them by tag, so an untagged spec renders as a bare overview with no operation
/// pages at all. Tagging happens here rather than on 53 `#[utoipa::path]`
/// annotations so the grouping is one curated list a reviewer can read, and a
/// newly-added route inherits its group from its path instead of silently
/// landing untagged (`operation_tags_cover_every_operation` asserts that).
const TAG_GROUPS: &[(&str, &str)] = &[
    (
        "Runs",
        "Launch, read, cancel, rerun and retry Runs; their events, logs, \
         results, workspace, artifacts and gates.",
    ),
    (
        "Repositories",
        "The governed repos Scarab knows about, their pipeline catalog, refs, \
         launch interface and manual dispatch.",
    ),
    (
        "Environments",
        "Org-level Environments and their governance; per-repo \
         Environments and their protection rules.",
    ),
    (
        "Plugins",
        "PluginInstallations: fetch a manifest to review, install \
         and uninstall, the kill switch, the PluginConnections the \
         CredentialBroker proxies to, and its journal of what each plugin \
         asked for.",
    ),
    (
        "Libraries",
        "Org-installed libraries: fetch a version to review, \
         install, upgrade and remove, yanks, and the sources trusted with forge \
         credentials.",
    ),
    (
        "Policies",
        "Policies: org Policies and Project typed settings with \
         their version history, the PolicyDecision logs, and the policy test \
         API.",
    ),
    (
        "Secrets",
        "Scoped secrets (org / repo / environment) and the effective-status \
         matrix that resolves them.",
    ),
    (
        "Webhooks",
        "Forge delivery endpoints. Called by the forge, not by clients; each \
         verifies its own signature.",
    ),
    (
        "Forge Connections",
        "The ForgeConnections Scarab authenticates to a forge with, and the \
         reconciliation that refreshes what they can see.",
    ),
    (
        "Auth & Identity",
        "Login/session, issued API tokens, the current principal, OIDC \
         discovery and JWKS, and RBAC role bindings.",
    ),
    ("System", "Liveness, readiness and Prometheus metrics."),
];

/// Which [`TAG_GROUPS`] entry an operation belongs to, decided by its path.
///
/// First match wins, so the order is load-bearing: `/…/bindings/import` is
/// access control rather than a repo operation, and `/…/repos/…/runs` is a Run
/// listing rather than a repo one. Returns `None` for a path no rule claims —
/// a test turns that into a build failure rather than an untagged operation.
fn tag_for_path(path: &str) -> Option<&'static str> {
    let group = if path.starts_with("/oauth/") || path.contains("/oauth/") {
        "Auth & Identity"
    } else if path.starts_with("/webhooks/") {
        "Webhooks"
    } else if path.starts_with("/v1/connections") || path.starts_with("/v1/forges/") {
        "Forge Connections"
    } else if path.starts_with("/.well-known/")
        || path.starts_with("/v1/auth/")
        || path == "/v1/me"
        || path.starts_with("/v1/me/")
        || path.starts_with("/v1/step-up/")
        || path.starts_with("/v1/security/")
        || path.contains("/security/")
        || path.contains("/passkeys/")
        || path.contains("bindings")
        || path.contains("/principals")
        || path.contains("/members/")
        || path.contains("/tokens")
    {
        "Auth & Identity"
    } else if matches!(
        path,
        "/healthz" | "/livez" | "/readyz" | "/metrics" | "/v1/about"
    ) {
        "System"
    } else if path.contains("/policies") || path.contains("/policy-") {
        // Before Runs: `/v1/runs/{id}/policy-decisions` is a Policy read.
        "Policies"
    } else if path.contains("/plugins")
        || path.contains("/plugin-fetch")
        || path.contains("/plugin-installations")
        || path == "/v1/orgs/{org}/gates"
    {
        "Plugins"
    } else if path.contains("/libraries") || path.contains("/library-") {
        "Libraries"
    } else if path.contains("/environments") || path.contains("/environment-migration-report") {
        "Environments"
    } else if path.contains("/secrets") {
        "Secrets"
    } else if path.contains("/runs") {
        "Runs"
    } else if path.starts_with("/v1/repos") || path == "/v1/orgs/{org}/repos" {
        "Repositories"
    } else {
        return None;
    };
    Some(group)
}

/// Every operation a `PathItem` actually declares. `utoipa` models the methods
/// as separate `Option` fields rather than a map, so walking them needs this.
fn path_item_operations(
    item: &mut utoipa::openapi::path::PathItem,
) -> impl Iterator<Item = &mut utoipa::openapi::path::Operation> {
    [
        &mut item.get,
        &mut item.put,
        &mut item.post,
        &mut item.delete,
        &mut item.options,
        &mut item.head,
        &mut item.patch,
        &mut item.trace,
    ]
    .into_iter()
    .flatten()
}

/// Stamps the curated group onto every operation and declares the groups
/// top-level, so the canonical `openapi.json` carries its own grouping.
struct TagGroups;

impl utoipa::Modify for TagGroups {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let mut used = std::collections::HashSet::new();
        for (path, item) in &mut openapi.paths.paths {
            let Some(group) = tag_for_path(path) else {
                continue;
            };
            for op in path_item_operations(item) {
                op.tags = Some(vec![group.to_owned()]);
            }
            used.insert(group);
        }
        // Declare only the groups actually in use, in TAG_GROUPS order — an
        // empty group would render as an empty sidebar section.
        openapi.tags = Some(
            TAG_GROUPS
                .iter()
                .filter(|(name, _)| used.contains(name))
                .map(|(name, description)| {
                    utoipa::openapi::tag::TagBuilder::new()
                        .name(*name)
                        .description(Some(*description))
                        .build()
                })
                .collect(),
        );
    }
}

/// Is this path reachable **without** a Scarab credential?
///
/// Liveness/readiness/metrics are probes; the auth endpoints are how a caller
/// gets a credential in the first place; a webhook is called by the forge and
/// authenticates itself by signature, not by anything of ours. Everything else
/// needs one, and [`SecuritySchemes`] says so per operation rather than only
/// once at the top — a generated client reads the operation.
fn is_public_path(path: &str) -> bool {
    path.starts_with("/webhooks/")
        || path.starts_with("/.well-known/")
        || path.starts_with("/oauth/")
        || path.starts_with("/v1/auth/")
        || matches!(
            path,
            "/healthz" | "/livez" | "/readyz" | "/metrics" | "/openapi.json"
        )
}

/// Declares HOW to authenticate to this API — which `openapi.json` did not say
/// at all before issued API tokens existed, because there was nothing to say:
/// the only credential was a browser session id.
struct SecuritySchemes;

impl utoipa::Modify for SecuritySchemes {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        use utoipa::openapi::security::{
            ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityScheme,
        };
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "apiToken",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("scarab_pat")
                    .description(Some(
                        "An issued API token: `Authorization: Bearer scarab_pat_…`. \
                         Mint one at `POST /v1/orgs/{org}/tokens`; it is scoped to one \
                         Org or Project, carries a role ceiling, and expires. This is \
                         what `scarab --token` / `SCARAB_TOKEN` sends.",
                    ))
                    .build(),
            ),
        );
        components.add_security_scheme(
            "sessionCookie",
            SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::with_description(
                "scarab_session",
                "A browser login session. Set by the OAuth flow, and — \
                 unlike a Bearer token — it rides ambiently, so every mutation must \
                 also double-submit the `scarab_csrf` cookie as `x-csrf-token`.",
            ))),
        );

        let required = vec![
            utoipa::openapi::security::SecurityRequirement::new::<&str, [&str; 0], &str>(
                "apiToken",
                [],
            ),
            utoipa::openapi::security::SecurityRequirement::new::<&str, [&str; 0], &str>(
                "sessionCookie",
                [],
            ),
        ];
        for (path, item) in &mut openapi.paths.paths {
            // An EMPTY list is not the same as saying nothing: it declares the
            // operation as deliberately unauthenticated, so a reader can tell a
            // public endpoint from one whose security someone forgot.
            let security = if is_public_path(path) {
                Vec::new()
            } else {
                required.clone()
            };
            for op in path_item_operations(item) {
                op.security = Some(security.clone());
            }
        }
    }
}

/// Documents the step-up guard (ADR-0073) on every operation it governs,
/// from the route table itself — so the spec cannot drift from what the
/// guard enforces: each crown jewel (and each conditional one) can answer
/// `403 step_up_required` with a [`step_up::StepUpRefusal`] body, a machine
/// caller `429` when it has too many requests waiting, and a conditional
/// Environment write `409` when the state changed under it.
struct StepUpResponses;

impl utoipa::Modify for StepUpResponses {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        use axum::http::Method;
        use utoipa::openapi::{ContentBuilder, Ref, RefOr, ResponseBuilder};
        const STEP_UP: &str = "`step_up_required`: a crown-jewel operation needs a \
             fresh StepUpConfirmation — a passkey in the caller's own browser (`mode` `window` \
             or `action`; `enroll` when there is no passkey yet). An API token or a Bearer \
             session gets `confirmation_url` instead: a one-time StepUpConfirmationRequest its \
             human confirms.";
        const TOO_MANY: &str = "an API token or Bearer session already has 10 step-up \
             confirmation requests waiting";
        const CHANGED: &str = "the governed state changed between this request's read and its \
             write (reload and retry), or the request conflicts with the current state";
        let plain = |d: &str| RefOr::T(ResponseBuilder::new().description(d).build());
        for entry in route_table() {
            let conditional = matches!(entry.op.class, step_up::Class::Conditional { .. });
            if !(conditional || matches!(entry.op.class, step_up::Class::CrownJewel(_))) {
                continue;
            }
            let Some(item) = openapi.paths.paths.get_mut(entry.path) else {
                continue;
            };
            let op = match entry.method {
                Method::POST => item.post.as_mut(),
                Method::PUT => item.put.as_mut(),
                Method::DELETE => item.delete.as_mut(),
                _ => None,
            };
            let Some(op) = op else { continue };
            let refusal = ContentBuilder::new()
                .schema(Some(Ref::from_schema_name("StepUpRefusal")))
                .build();
            let responses = &mut op.responses.responses;
            match responses.get_mut("403") {
                Some(RefOr::T(resp)) => {
                    if !resp.description.contains("step_up_required") {
                        resp.description = format!("{} — or {STEP_UP}", resp.description);
                    }
                    resp.content
                        .entry("application/json".to_string())
                        .or_insert(refusal);
                }
                Some(RefOr::Ref(_)) => {}
                None => {
                    let resp = ResponseBuilder::new()
                        .description(format!("{STEP_UP} Or the caller's role is insufficient."))
                        .content("application/json", refusal)
                        .build();
                    responses.insert("403".to_string(), RefOr::T(resp));
                }
            }
            responses
                .entry("429".to_string())
                .or_insert_with(|| plain(TOO_MANY));
            if conditional {
                responses
                    .entry("409".to_string())
                    .or_insert_with(|| plain(CHANGED));
            }
        }
    }
}

/// The generated OpenAPI document. The pipeline request schema is the IR subset.
#[derive(OpenApi)]
#[openapi(
    modifiers(&TagGroups, &SecuritySchemes, &StepUpResponses),
    paths(
        healthz,
        livez,
        readyz,
        metrics,
        jwks,
        openid_configuration,
        login,
        search_principals,
        oauth_login_redirect,
        oauth_callback,
        auth_providers,
        begin_link_identity,
        identity_merge,
        confirm_identity_merge,
        unlink_identity,
        logout,
        me,
        about,
        mint_api_token,
        list_api_tokens,
        revoke_api_token,
        plugin::endpoint::plugin_endpoint,
        plugin::oauth_server::authorization_server_metadata,
        plugin::oauth_server::protected_resource_metadata,
        plugin::oauth_server::describe_authorization_request,
        plugin::oauth_server::consent,
        plugin::oauth_server::token,
        plugin::oauth_server::list_connected_apps,
        plugin::oauth_server::revoke_connected_app,
        plugin::oauth_server::list_client_metadata_hosts,
        plugin::oauth_server::put_client_metadata_host,
        plugin::oauth_server::delete_client_metadata_host,
        mint_own_api_token,
        list_own_api_tokens,
        revoke_own_api_token,
        list_bindings,
        get_member,
        put_binding,
        delete_binding,
        import_bindings,
        github_webhook,
        forgejo_webhook,
        put_environment,
        get_environment,
        list_environments,
        delete_environment,
        org_environments::list_org_environments,
        org_environments::get_org_environment,
        org_environments::put_org_environment,
        org_environments::delete_org_environment,
        org_environments::list_orphaned_secrets,
        org_environments::duplicate_org_environment,
        org_environments::get_environment_eligibility,
        org_environments::put_environment_eligibility,
        org_environments::get_environment_protection,
        org_environments::put_environment_protection,
        org_environments::list_environment_projects,
        org_environments::get_environment_project_overlay,
        org_environments::put_environment_project_overlay,
        org_environments::delete_environment_project_overlay,
        org_environments::get_environment_project_privilege_grant,
        org_environments::put_environment_project_privilege_grant,
        org_environments::delete_environment_project_privilege_grant,
        libraries::list_libraries,
        libraries::get_library_installation,
        libraries::fetch_library,
        libraries::install_library,
        libraries::remove_library,
        libraries::yank_library,
        libraries::unyank_library,
        libraries::trust_library_source,
        libraries::untrust_library_source,
        libraries::get_yank_impact,
        run_origin::get_step_origin,
        run_origin::get_run_manifest,
        refused_runs::list_refused_runs,
        schedules::list_schedules,
        policies::list_org_policies,
        policies::create_org_policy,
        policies::get_org_policy,
        policies::update_org_policy,
        policies::delete_org_policy,
        policies::list_org_policy_versions,
        policies::list_project_policies,
        policies::create_project_policy,
        policies::get_project_policy,
        policies::update_project_policy,
        policies::delete_project_policy,
        policies::list_project_policy_versions,
        policies::policy_test,
        policies::policy_test_replay,
        policies::check_org_policy,
        policies::list_policy_checkpoints,
        policies::list_org_policy_decisions,
        policies::org_policy_decision_counts,
        policies::list_run_policy_decisions,
        plugin::admin::fetch_plugin_manifest,
        plugin::admin::list_plugins,
        plugin::admin::install_plugin,
        plugin::admin::get_plugin,
        plugin::admin::get_plugin_by_id,
        plugin::admin::uninstall_plugin,
        plugin::admin::kill_plugin,
        plugin::admin::enable_plugin,
        plugin::admin::fetch_plugin_upgrade,
        plugin::admin::upgrade_plugin,
        plugin::admin::put_plugin_storage,
        plugin::admin::delete_plugin_storage,
        plugin::admin::list_plugin_connections,
        plugin::admin::plugin_broker_journal,
        plugin::admin::put_plugin_connection,
        plugin::admin::delete_plugin_connection,
        secret_matrix,
        org_secret_matrix,
        secret_match::org_secret_match,
        secret_match::get_leak_check_limits,
        secret_match::put_leak_check_limits,
        fork_run_approval::get_fork_run_approval,
        fork_run_approval::put_fork_run_approval,
        silence_secret_cell,
        unsilence_secret_cell,
        list_connections,
        create_connection,
        delete_connection,
        assign_connection_org,
        resync_connection,
        connection_preflight,
        github_app_info,
        available_repos,
        org_repos,
        bind_repo,
        register_repo_webhook,
        unbind_repo,
        ingest_step_results,
        create_run,
        dispatch,
        list_refs,
        list_pipelines,
        pipeline_interface,
        list_runs,
        list_projects,
        list_repo_runs,
        get_run,
        get_events,
        get_logs,
        get_step_logs,
        get_step_logs_raw,
        get_service_logs_raw,
        get_services,
        get_service_logs,
        attach_step,
        debug_pod_step,
        rerun_step,
        retry_step,
        rerun_plan,
        pin_run_snapshots,
        unpin_run_snapshots,
        cancel_run,
        list_artifacts,
        download_artifact,
        get_step_results,
        get_attempt_consumed,
        list_workspace,
        get_workspace_file,
        approve_gate,
        reject_gate,
        release_gate_external,
        plugin::gates::list_pending_gates,
        put_secret,
        list_secrets,
        delete_secret,
        step_up::ceremony::me_security,
        step_up::ceremony::passkey_registration_options,
        step_up::ceremony::passkey_registration,
        step_up::ceremony::remove_passkey,
        step_up::ceremony::step_up_options,
        step_up::ceremony::step_up_confirm,
        step_up::requests::get_request,
        step_up::requests::request_options,
        step_up::requests::confirm_request,
        step_up::events::my_security_events,
        step_up::events::security_events,
        step_up::events::org_security_events,
        step_up::events::org_security_summary,
        step_up::admin::reset_member_passkeys
    ),
    components(schemas(
        CreateRunRequest,
        DispatchRequest,
        DispatchKind,
        PipelineCatalogResponse,
        CatalogEntry,
        RefsResponse,
        RefDto,
        PipelineInterfaceResponse,
        PipelineDto,
        StepDto,
        CreateRunResponse,
        RunListResponse,
        RunSummaryDto,
        WaitingGateDto,
        RunStatusResponse,
        SnapshotRetentionDto,
        RerunPlanResponse,
        PlannedStepDto,
        PlanReasonDto,
        ExpiredInputDto,
        StepStatusDto,
        GateResolutionDto,
        GateNoteDto,
        StepServiceDto,
        AttemptDto,
        ServiceStatusDto,
        StepResultDto,
        ConsumedDto,
        ArtifactDto,
        WorkspaceEntryDto,
        WorkspaceListing,
        PutSecretRequest,
        RejectGateRequest,
        ExternalGateVerdict,
        plugin::gates::PluginGateRelease,
        plugin::gates::PendingGateDto,
        plugin::gates::PendingGatesPage,
        SecretListResponse,
        SecretMatrix,
        SecretMatrixRow,
        OrgSecretMatrix,
        OrgSecretMatrixRow,
        secret_match::SecretMatchRequest,
        secret_match::SecretMatchResponse,
        secret_match::SecretMatch,
        secret_match::SecretMatchScope,
        secret_match::SecretMatchConnectionKind,
        secret_match::SecretMatchSearched,
        secret_match::SecretMatchRefusal,
        secret_match::LeakCheckLimitsDto,
        secret_match::LeakCheckLimitsUpdate,
        secret_match::LeakCheckCallerRole,
        fork_run_approval::ForkRunApprovalDto,
        fork_run_approval::ForkRunApprovalSettingDto,
        fork_run_approval::ForkRunApprovalUpdate,
        SilenceCellRequest,
        ConnectionDto,
        CreateConnectionRequest,
        AssignConnectionOrgRequest,
        ConnectionOrgDto,
        CreatedConnectionDto,
        AvailableRepoDto,
        OrgRepoDto,
        OrgReposPageDto,
        UnlistedConnectionDto,
        BindRepoRequest,
        BindRepoResultDto,
        ResyncResultDto,
        ConnectionPreflightDto,
        GithubAppDto,
        CapabilityRequirementDto,
        GrantedPermissionDto,
        MeResponse,
        AboutDto,
        AuthProviderDto,
        LinkIdentityRequest,
        LinkIdentityResponse,
        IdentityMergeDto,
        ConfirmIdentityMergeRequest,
        IdentityMergedDto,
        PrincipalDto,
        MemberDto,
        people::PersonDto,
        PrincipalIdentityDto,
        MintTokenRequest,
        MintOwnTokenRequest,
        MintedTokenDto,
        ApiTokenDto,
        TokenSort,
        org_environments::OrgEnvironmentDto,
        org_environments::OrphanedSecretsDto,
        org_environments::EnvironmentDeleteBlockersDto,
        org_environments::EnvironmentProjectSecretKeysDto,
        org_environments::PutOrgEnvironmentRequest,
        org_environments::DuplicateOrgEnvironmentRequest,
        org_environments::DuplicateOrgEnvironmentResponse,
        org_environments::DuplicateCopiedDto,
        org_environments::DuplicatedSecretsDto,
        org_environments::DuplicateNotCopiedDto,
        org_environments::DuplicatePolicyDto,
        org_environments::EnvironmentEligibilityDto,
        org_environments::ProjectEnvironmentDto,
        org_environments::EnvironmentProtectionRulesDto,
        org_environments::EffectiveProtectionDto,
        org_environments::ApprovalGateRulesDto,
        org_environments::MissingGateModeDto,
        org_environments::EnvironmentProjectPrivilegeGrantDto,
        org_environments::ImageGrantDto,
        org_environments::PutEnvironmentProtectionRequest,
        org_environments::PutApprovalGateRules,
        GateApprovalDto,
        org_environments::PutEnvironmentProjectOverlayRequest,
        org_environments::EnvironmentProjectOverlayDto,
        org_environments::PutEnvironmentProjectPrivilegeGrantRequest,
        org_environments::EnvironmentProjectDto,
        libraries::OrgLibrariesDto,
        libraries::LibraryInstallationDto,
        libraries::LibraryYankDto,
        libraries::FetchLibraryRequest,
        libraries::FetchedLibraryDto,
        libraries::InstalledVersionDto,
        libraries::InstallLibraryRequest,
        libraries::YankLibraryRequest,
        libraries::YankImpactDto,
        CompileErrorDto,
        CompileErrorResponse,
        refused_runs::RefusedRunDto,
        refused_runs::RefusedRunListResponse,
        schedules::ScheduleDto,
        schedules::ScheduleFireDto,
        schedules::ScheduleListResponse,
        libraries::YankImpactRunDto,
        run_origin::OriginLinkDto,
        run_origin::RunYankDto,
        run_origin::RunEnvironmentDto,
        run_origin::GateOutputDto,
        run_origin::PluginGateViewDto,
        run_origin::BoundInputDto,
        run_origin::RenderedSpecDto,
        run_origin::StepOriginDto,
        run_origin::InvokedDto,
        WaitingForDto,
        run_origin::RunManifestDto,
        libraries::TrustedSourceDto,
        libraries::TrustGrantDto,
        libraries::TrustSourceRequest,
        policies::PolicyDto,
        policies::PolicyVersionDto,
        policies::CreatePolicyRequest,
        policies::UpdatePolicyRequest,
        policies::PolicyDecisionRecordDto,
        policies::PolicyDecisionPageDto,
        policies::PolicyTestRequest,
        policies::PolicyTestPipeline,
        policies::PolicyTestTrigger,
        policies::PolicyTestResponse,
        policies::PolicyReadsDto,
        policies::PolicyTestCompiledDto,
        policies::RuleReadsDto,
        policies::PolicyCheckRequest,
        policies::PolicyCheckResponse,
        policies::PolicyDiagnosticDto,
        policies::PolicyCheckpointDto,
        policies::PolicyReplayRequest,
        policies::PolicyReplayResponse,
        policies::ReplayChangeDto,
        policies::PolicyDecisionCountsDto,
        policies::PolicyCountsDto,
        plugin::admin::PluginCapabilityDto,
        plugin::admin::RequestRuleDto,
        plugin::admin::ConnectionSlotDto,
        plugin::admin::PluginManifestDto,
        plugin::admin::GateDefinitionDto,
        plugin::admin::GateFieldDto,
        plugin::admin::FetchPluginManifestRequest,
        plugin::admin::FetchedPluginManifestDto,
        plugin::admin::InstalledPluginManifestDto,
        plugin::admin::FetchPluginUpgradeRequest,
        plugin::admin::ManifestDiffGroupDto,
        plugin::admin::ManifestDiffDto,
        plugin::admin::FetchedPluginUpgradeDto,
        plugin::admin::UpgradePluginRequest,
        plugin::admin::InstallationStateDto,
        plugin::admin::RuntimeStatusDto,
        plugin::admin::PluginInstallationDto,
        plugin::admin::PluginStorageDto,
        plugin::admin::PluginStorageRequest,
        plugin::admin::InstallPluginRequest,
        plugin::admin::UninstalledPluginDto,
        plugin::admin::PluginConnectionDto,
        plugin::admin::PutPluginConnectionRequest,
        plugin::admin::BrokerJournalPhaseDto,
        plugin::admin::BrokerJournalEntryDto,
        plugin::admin::BrokerJournalPage,
        step_up::OpSummary,
        step_up::StepUpRefusal,
        step_up::WebauthnChallengeDto,
        step_up::ceremony::PasskeyDto,
        step_up::ceremony::MeSecurityResponse,
        step_up::ceremony::PasskeyRegistrationOptionsRequest,
        step_up::ceremony::PasskeyRegistrationRequest,
        step_up::ceremony::StepUpConfirmRequest,
        step_up::ceremony::StepUpConfirmResponse,
        step_up::requests::StepUpRequestDto,
        step_up::requests::StepUpRequestResultDto,
        step_up::events::SecurityEventDto,
        step_up::events::SecurityEventsResponse,
        step_up::events::OrgSecuritySummary,
        step_up::admin::PasskeyResetDto
    ))
)]
pub struct ApiDoc;

/// The generated OpenAPI document as pretty JSON — the stable artifact clients
/// generate from and CI diffs against (ADR-0012, 0028). This is the exact
/// document served at `/openapi.json`.
pub fn openapi_json() -> String {
    ApiDoc::openapi()
        .to_pretty_json()
        .expect("OpenAPI document serializes")
}

/// Build the HTTP router bound to `state`.
pub fn router(state: AppState) -> Router {
    router_inner(state)
}

fn router_inner(state: AppState) -> Router {
    // The single route list lives in `routes.rs`, each route registered with
    // its ADR-0073 classification.
    routes::Routes::main_router()
        // ADR-0073: the step-up guard runs on every matched route, deciding
        // from the route's registered classification.
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            |State(st): State<AppState>,
             req: axum::extract::Request,
             next: axum::middleware::Next| {
                step_up::guard::guard(route_table(), st, req, next)
            },
        ))
        // The embedded web UI (ADR-0054): a GET or HEAD no API route claimed
        // falls through here — a real file from dist/, else index.html (SPA
        // client routing). Under `/v1`, `/webhooks` and `/.well-known`, and
        // for any other method, it answers a JSON 404 instead ([`serve_ui`]).
        // Same-origin by construction: no CORS anywhere.
        .fallback(serve_ui)
        // A confirmed step-up request replays through this same router.
        .layer(Extension(step_up::requests::ReplayRouter(router_inner)))
        // Request-id correlation on every route (ADR-0053).
        .layer(axum::middleware::from_fn(request_id_middleware))
        .with_state(state)
}

/// Serve the SPA (ADR-0054): a request for a real file under the dist dir
/// gets it; anything else (a client-side route like `/acme/web/runs/…`) gets
/// index.html. Path traversal is rejected by segment sanitization. With no
/// UI dir configured (dev API-only), non-API paths are plain 404s. A path
/// under an API prefix, or a method other than GET or HEAD, is a JSON 404
/// ([`no_api_route`]) whether or not a UI is configured.
///
/// Every answer forbids framing (`frame-ancestors 'none'`, `X-Frame-Options:
/// DENY`): the step-up confirm page is a human's last look at what a token
/// asked to run, and a framed one could be click-jacked (ADR-0073 §6).
async fn serve_ui(
    State(st): State<AppState>,
    method: axum::http::Method,
    uri: axum::http::Uri,
) -> Response {
    let mut resp = if is_api_path(uri.path())
        || !matches!(method, axum::http::Method::GET | axum::http::Method::HEAD)
    {
        no_api_route(&method, &uri)
    } else {
        serve_ui_file(&st, &uri).await
    };
    let headers = resp.headers_mut();
    headers.insert(
        axum::http::header::CONTENT_SECURITY_POLICY,
        axum::http::HeaderValue::from_static("frame-ancestors 'none'"),
    );
    headers.insert(
        axum::http::header::X_FRAME_OPTIONS,
        axum::http::HeaderValue::from_static("DENY"),
    );
    resp
}

/// Is `path` under a prefix only the API answers (`/v1`, `/webhooks`,
/// `/.well-known`)? No web UI route lives there, so the fallback must not
/// answer it with index.html.
fn is_api_path(path: &str) -> bool {
    ["/v1", "/webhooks", "/.well-known"]
        .iter()
        .any(|p| path == *p || path.starts_with(&format!("{p}/")))
}

/// The answer for a request no route matched under an API prefix, or with
/// a method other than GET or HEAD: a JSON 404, never the web UI. The web
/// UI's 200 used to answer these, so a client that sent a Step id with a
/// raw `/` in its URL (`/v1/runs/r/steps/amd64/image/results`) was told it
/// succeeded: the results sidecar logged "results posted" and nothing was
/// stored.
fn no_api_route(method: &axum::http::Method, uri: &axum::http::Uri) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({
            "code": "not_found",
            "message": format!(
                "no API route for {method} {}: name a step by its key, and \
                 percent-encode (`%2F`) a path segment that holds `/`",
                uri.path()
            ),
        })),
    )
        .into_response()
}

async fn serve_ui_file(st: &AppState, uri: &axum::http::Uri) -> Response {
    let Some(dir) = &st.ui_dir else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let rel = uri.path().trim_start_matches('/');
    let mut path = dir.clone();
    // Segment-wise join: never let `..` (or an absolute segment) escape dist.
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
            continue;
        }
        path.push(seg);
    }
    let file = if path.is_file() {
        path
    } else {
        dir.join("index.html")
    };
    match tokio::fs::read(&file).await {
        Ok(bytes) => {
            let mime = match file
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
            {
                "html" => "text/html; charset=utf-8",
                "js" => "application/javascript",
                "css" => "text/css",
                "svg" => "image/svg+xml",
                "png" => "image/png",
                "ico" => "image/x-icon",
                "json" => "application/json",
                "woff2" => "font/woff2",
                _ => "application/octet-stream",
            };
            let mut resp = bytes.into_response();
            resp.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static(mime),
            );
            resp
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

// ---------------------------------------------------------------------------
// Wire vocabulary (matches the durable store's on-disk vocabulary).
// ---------------------------------------------------------------------------

fn run_status_name(s: RunStatus) -> &'static str {
    match s {
        RunStatus::Pending => "pending",
        RunStatus::Running => "running",
        RunStatus::Suspended => "suspended",
        RunStatus::Succeeded => "succeeded",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
        RunStatus::DeadLettered => "dead_lettered",
    }
}

fn step_status_name(s: StepStatus) -> &'static str {
    match s {
        StepStatus::Pending => "pending",
        StepStatus::Ready => "ready",
        StepStatus::Running => "running",
        StepStatus::Succeeded => "succeeded",
        StepStatus::Failed => "failed",
        StepStatus::Skipped => "skipped",
        StepStatus::Cancelled => "cancelled",
    }
}

#[cfg(test)]
mod grant_admission_tests {
    use super::{admit_k8s_overlay, admit_step_grants};
    use scarab_pipeline::StepSecurity;
    use scarab_project::{EnvironmentProjectPrivilegeGrant, ImageGrant};

    /// `web`'s privilege grant in `prod`.
    fn grant(
        privileged_images: Vec<ImageGrant>,
        permit_k8s_overlay: bool,
    ) -> EnvironmentProjectPrivilegeGrant {
        EnvironmentProjectPrivilegeGrant {
            org: "acme".into(),
            environment: "prod".into(),
            project: "web".into(),
            privileged_images,
            permit_k8s_overlay,
        }
    }

    const IMG: &str = "ghcr.io/acme/deployer@sha256:aaaa";

    /// The shipped `author_overlay` lists.
    fn shipped() -> scarab_executor_k8s::AuthorOverlayConfig {
        scarab_executor_k8s::AuthorOverlayConfig::default()
    }

    #[test]
    fn k8s_overlay_none_is_always_admitted_as_none() {
        assert_eq!(
            admit_k8s_overlay(None, None, false, &shipped()).unwrap(),
            None
        );
    }

    #[test]
    fn k8s_overlay_rejected_without_environment() {
        let overlay = serde_json::json!({"spec": {"schedulerName": "x"}});
        let err = admit_k8s_overlay(None, Some(&overlay), false, &shipped()).unwrap_err();
        assert!(err
            .join("; ")
            .contains("requires a target Environment that permits"));
    }

    #[test]
    fn k8s_overlay_rejected_when_environment_does_not_permit() {
        let overlay = serde_json::json!({"spec": {"schedulerName": "x"}});
        // The Project holds no grant in the Environment.
        let g: Option<EnvironmentProjectPrivilegeGrant> = None;
        let err =
            admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped()).unwrap_err();
        assert!(err.join("; ").contains("permit_k8s_overlay"));
    }

    #[test]
    fn k8s_overlay_admitted_when_environment_permits() {
        let overlay = serde_json::json!({"spec": {"nodeSelector": {"pool": "ci"}}});
        let g = Some(grant(vec![], true));
        assert_eq!(
            admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped()).unwrap(),
            Some(overlay)
        );
    }

    /// A fork pull request's Run (or one locked out of its Environment) is
    /// refused an overlay even where the grant permits overlays: its author
    /// controls the Pipeline.
    #[test]
    fn k8s_overlay_refused_when_locked_out_even_when_environment_permits() {
        let overlay = serde_json::json!({"spec": {"serviceAccountName": "pusher"}});
        let g = Some(grant(vec![], true));
        let err = admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), true, &shipped())
            .unwrap_err()
            .join("; ");
        assert!(err.contains("fork pull request"), "{err}");
        // No overlay asked: nothing to refuse.
        assert_eq!(
            admit_k8s_overlay(Some(g.as_ref()), None, true, &shipped()).unwrap(),
            None
        );
    }

    /// A permitting grant, for the reserved-key cases below.
    fn permitting() -> Option<EnvironmentProjectPrivilegeGrant> {
        Some(grant(vec![], true))
    }

    /// git-bug da0af59 item 2: the Helm Services select on
    /// `app.kubernetes.io/name` + `/instance`, so a step Pod carrying them
    /// joins the server's Service, and `scarab.io/*` keys drive harvest. A
    /// permitting grant does not reach them: each reserved prefix is refused
    /// as a label and as an annotation, a `null` that would delete one too.
    #[test]
    fn k8s_overlay_refuses_reserved_label_and_annotation_keys_even_when_permitted() {
        let g = permitting();
        for field in ["labels", "annotations"] {
            for key in [
                "app.kubernetes.io/name",
                "scarab.io/run",
                "scarab.dev/ws-drain-first-failure-ms",
            ] {
                for value in [serde_json::json!("x"), serde_json::Value::Null] {
                    let overlay = serde_json::json!({"metadata": {field: {key: value}}});
                    let err =
                        admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped())
                            .expect_err(&format!("{field} `{key}` = {value} must be refused"))
                            .join("; ");
                    assert!(
                        err.contains("reserved") && err.contains(key),
                        "{field} `{key}`: {err}"
                    );
                }
            }
        }
    }

    /// A `null` `metadata`, `labels` or `annotations` deletes every key under
    /// it, the reserved ones included.
    #[test]
    fn k8s_overlay_refuses_wholesale_deletion_of_labels_or_annotations() {
        let g = permitting();
        for overlay in [
            serde_json::json!({"metadata": null}),
            serde_json::json!({"metadata": {"labels": null}}),
            serde_json::json!({"metadata": {"annotations": null}}),
        ] {
            assert!(
                admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped()).is_err(),
                "{overlay} must be refused"
            );
        }
    }

    /// The executor names each Pod and finds it again by that name; owner
    /// references and finalizers decide when it is deleted. A permitting
    /// grant reaches none of them (review of da0af59: a renamed Pod runs on
    /// out of reach, a finalizer keeps a torn-down Pod alive).
    #[test]
    fn k8s_overlay_refuses_the_pods_identity_and_lifecycle_fields_even_when_permitted() {
        let g = permitting();
        for field in [
            "name",
            "generateName",
            "namespace",
            "ownerReferences",
            "finalizers",
        ] {
            for value in [
                serde_json::json!("x"),
                serde_json::json!(["x"]),
                serde_json::Value::Null,
            ] {
                let overlay = serde_json::json!({"metadata": {field: value}});
                let err = admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped())
                    .expect_err(&format!("metadata.{field} = {value} must be refused"))
                    .join("; ");
                assert!(err.contains(&format!("metadata.{field}")), "{field}: {err}");
            }
        }
    }

    /// Unreserved metadata the operator lists and the rest of the Pod still
    /// pass under the grant.
    #[test]
    fn k8s_overlay_admits_listed_labels_and_placement_when_permitted() {
        let g = permitting();
        let overlay = serde_json::json!({
            "metadata": {
                "labels": {"team": "x", "example.com/app.kubernetes.io": "y"},
                "annotations": {"note": "z"}
            },
            "spec": {"nodeSelector": {"pool": "ci"}}
        });
        let allowed = scarab_executor_k8s::AuthorOverlayConfig {
            label_keys: vec!["team".into(), "example.com/*".into()],
            annotation_keys: vec!["note".into()],
            toleration_keys: vec![],
        };
        assert_eq!(
            admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &allowed).unwrap(),
            Some(overlay)
        );
    }

    /// RT-3: labels and annotations are operator-listed keys. Under the
    /// shipped default a cloud-role annotation and a label a NetworkPolicy
    /// may select on are refused at Run creation, naming the config key; once
    /// listed they are admitted; a reserved key stays refused when its prefix
    /// is listed.
    #[test]
    fn k8s_overlay_metadata_keys_need_the_operators_list() {
        let g = permitting();
        let annotation = serde_json::json!({"metadata":{"annotations":{
            "iam.amazonaws.com/role":"arn:aws:iam::1:role/admin"}}});
        let label = serde_json::json!({"metadata":{"labels":{"role":"db-client"}}});
        for (overlay, config_key) in [
            (&annotation, "author_overlay.annotation_keys"),
            (&label, "author_overlay.label_keys"),
        ] {
            let err = admit_k8s_overlay(Some(g.as_ref()), Some(overlay), false, &shipped())
                .expect_err(&format!("{overlay} must be refused"))
                .join("; ");
            assert!(err.contains(config_key), "{overlay}: {err}");
        }
        let allowed = scarab_executor_k8s::AuthorOverlayConfig {
            label_keys: vec!["role".into(), "scarab.io/*".into()],
            annotation_keys: vec!["iam.amazonaws.com/role".into()],
            toleration_keys: vec![],
        };
        for overlay in [&annotation, &label] {
            assert!(
                admit_k8s_overlay(Some(g.as_ref()), Some(overlay), false, &allowed).is_ok(),
                "{overlay} is listed"
            );
        }
        let reserved = serde_json::json!({"metadata":{"labels":{"scarab.io/x":"1"}}});
        let err = admit_k8s_overlay(Some(g.as_ref()), Some(&reserved), false, &allowed)
            .unwrap_err()
            .join("; ");
        assert!(err.contains("reserved"), "{err}");
    }

    /// git-bug 24a3126 / 743545c: a permitting grant covers only the author
    /// allowlist. A Secret reference, the server's ServiceAccount, its token,
    /// the host's PID namespace, a hostPath volume and a privileged step are
    /// each refused at Run creation, naming the field.
    #[test]
    fn k8s_overlay_refuses_fields_outside_the_allowlist_even_when_permitted() {
        let g = permitting();
        for (overlay, field) in [
            (
                serde_json::json!({"spec":{"volumes":[
                    {"name":"x","secret":{"secretName":"scarab-build-a1-0000-token"}}]}}),
                "spec.volumes[].secret",
            ),
            (
                serde_json::json!({"spec":{"volumes":[
                    {"name":"x","projected":{"sources":[{"secret":{"name":"scarab"}}]}}]}}),
                "spec.volumes[].projected",
            ),
            (
                serde_json::json!({"spec":{"containers":[{"name":"step","env":[
                    {"name":"T","valueFrom":{"secretKeyRef":{"name":"scarab","key":"k"}}}]}]}}),
                "spec.containers[step].env[].valueFrom",
            ),
            (
                serde_json::json!({"spec":{"containers":[{"name":"step","envFrom":[
                    {"secretRef":{"name":"scarab"}}]}]}}),
                "spec.containers[step].envFrom",
            ),
            (
                serde_json::json!({"spec":{"serviceAccountName":"scarab"}}),
                "spec.serviceAccountName",
            ),
            (
                serde_json::json!({"spec":{"automountServiceAccountToken":true}}),
                "spec.automountServiceAccountToken",
            ),
            (serde_json::json!({"spec":{"hostPID":true}}), "spec.hostPID"),
            (
                serde_json::json!({"spec":{"volumes":[{"name":"r","hostPath":{"path":"/"}}]}}),
                "spec.volumes[].hostPath",
            ),
            (
                serde_json::json!({"spec":{"containers":[
                    {"name":"step","securityContext":{"privileged":true}}]}}),
                "spec.containers[step].securityContext",
            ),
        ] {
            let err = admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped())
                .expect_err(&format!("{overlay} must be refused"))
                .join("; ");
            assert!(err.contains(&format!("`{field}`")), "{overlay}: {err}");
        }
    }

    /// An overlay inside the allowlist is admitted as written.
    #[test]
    fn k8s_overlay_admits_an_allowed_step_container_change_when_permitted() {
        let g = permitting();
        let overlay = serde_json::json!({"spec":{
            "volumes":[{"name":"scratch","emptyDir":{}}],
            "containers":[{"name":"step",
                "resources":{"limits":{"nvidia.com/gpu":"1"}},
                "env":[{"name":"EXTRA","value":"1"}],
                "volumeMounts":[{"name":"scratch","mountPath":"/scratch"}]}]
        }});
        assert_eq!(
            admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped()).unwrap(),
            Some(overlay)
        );
    }

    #[test]
    fn no_request_is_baseline() {
        let g = admit_step_grants(None, None, IMG, false).unwrap();
        assert!(!g.run_as_root && !g.privileged && g.add_capabilities.is_empty());
    }

    #[test]
    fn run_as_root_is_self_service_without_environment() {
        let sec = StepSecurity {
            run_as_root: true,
            ..Default::default()
        };
        let g = admit_step_grants(None, Some(&sec), IMG, false).unwrap();
        assert!(g.run_as_root);
    }

    /// git-bug 1a20384: `run_as_user: 0` is admitted exactly as
    /// `run_as_root: true` is (the executor then pins uid 0); a non-zero uid
    /// is no grant at all.
    #[test]
    fn run_as_user_zero_is_admitted_as_run_as_root() {
        let zero = StepSecurity {
            run_as_user: Some(0),
            ..Default::default()
        };
        let g = admit_step_grants(None, Some(&zero), IMG, false).unwrap();
        assert!(g.run_as_root);
        let user = StepSecurity {
            run_as_user: Some(1000),
            ..Default::default()
        };
        let g = admit_step_grants(None, Some(&user), IMG, false).unwrap();
        assert!(!g.run_as_root && !g.privileged && g.add_capabilities.is_empty());
    }

    #[test]
    fn governed_grant_without_environment_is_rejected() {
        let sec = StepSecurity {
            privileged: true,
            ..Default::default()
        };
        let err = admit_step_grants(None, Some(&sec), IMG, false).unwrap_err();
        assert!(err
            .iter()
            .any(|v| v.contains("require a target Environment")));
    }

    #[test]
    fn governed_grant_admitted_for_whitelisted_digest() {
        let sec = StepSecurity {
            privileged: true,
            ..Default::default()
        };
        let p = Some(grant(
            vec![ImageGrant {
                image_digest: "sha256:aaaa".into(),
                privileged: true,
                capabilities: vec![],
            }],
            false,
        ));
        let g = admit_step_grants(Some(p.as_ref()), Some(&sec), IMG, false).unwrap();
        assert!(g.privileged);
    }
}

#[cfg(test)]
mod debug_pod_tests {
    use super::{debug_pod_plan, ApiError};
    use scarab_engine::{Db, RunId, StepId, StepSpec, Timestamp};
    use scarab_testkit::InMemoryDb;

    /// The debug Pod starts the image the Step launched with: its stored
    /// image is a template, rendered with the Run's parameters and the
    /// Step's coordinate. Before, it started the template text as an image.
    #[tokio::test]
    async fn the_debug_pod_runs_the_rendered_image() {
        let db = InMemoryDb::new();
        let run = RunId("r".into());
        let step = StepId("s".into());
        db.create_run(&run, 2, 1, Timestamp(0)).await.unwrap();
        db.set_run_params(
            &run,
            &std::collections::BTreeMap::from([("tag".to_string(), serde_json::json!("1.36"))]),
        )
        .await
        .unwrap();
        let spec: StepSpec = serde_json::from_value(serde_json::json!({
            "image": "busybox:${{ inputs.tag }}-${{ matrix.os }}",
            "command": [],
            "env": [],
            "matrix_values": { "os": "linux" }
        }))
        .unwrap();
        db.create_step_run(&run, &step, Some(&spec), &[], Timestamp(0))
            .await
            .unwrap();
        let Ok((_, image, _, _)) = debug_pod_plan(&db, &run, &step).await else {
            panic!("the debug Pod plan failed");
        };
        assert_eq!(image, "busybox:1.36-linux");

        // An image that does not render is refused, not started as text.
        let bad = StepId("bad".into());
        let spec: StepSpec = serde_json::from_value(serde_json::json!({
            "image": "busybox:${{ inputs.missing }}",
            "command": [],
            "env": []
        }))
        .unwrap();
        db.create_step_run(&run, &bad, Some(&spec), &[], Timestamp(0))
            .await
            .unwrap();
        match debug_pod_plan(&db, &run, &bad).await {
            Err(ApiError::BadRequest(m)) => assert!(m.contains("does not render"), "{m}"),
            Err(_) => panic!("expected a bad request"),
            Ok((_, image, _, _)) => panic!("expected a refusal, got image {image}"),
        }
    }
}

#[cfg(test)]
mod compile_tests {
    use super::{compile_bounded, off_runtime};
    use std::time::Duration;

    /// A compile runs off the async workers: one that takes too long, or
    /// panics, is an error with the reason, and the server keeps running.
    #[tokio::test]
    async fn work_off_the_runtime_is_bounded_in_time_and_contains_a_panic() {
        let slow = off_runtime(Duration::from_millis(10), || {
            std::thread::sleep(Duration::from_millis(100))
        })
        .await
        .unwrap_err();
        assert_eq!(slow, "did not finish within 0.01 seconds");
        let panicked = off_runtime(Duration::from_secs(5), || -> u8 { panic!("boom") })
            .await
            .unwrap_err();
        assert!(panicked.starts_with("stopped:"), "{panicked}");
        assert_eq!(off_runtime(Duration::from_secs(5), || 7).await, Ok(7));

        let (ir, _) = compile_bounded(
            "steps: [{ id: a, image: busybox }]".into(),
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(ir.steps.len(), 1);
        let e = compile_bounded("steps: [{ id: a }]".into(), Default::default())
            .await
            .unwrap_err();
        assert!(e.contains("step `a`"), "{e}");
    }
}
