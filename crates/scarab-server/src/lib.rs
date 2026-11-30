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

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use utoipa::{OpenApi, ToSchema};
use uuid::Uuid;

// MOVED-ITEM-IMPORTS
use crate::api::auth::identities::{
    ConfirmIdentityMergeRequest, IdentityMergeDto, IdentityMergedDto, LinkIdentityRequest,
    LinkIdentityResponse,
};
use crate::api::auth::login::AuthProviderDto;
use crate::api::auth::me::MeResponse;
use crate::api::auth::rbac::{MemberDto, PrincipalDto, PrincipalIdentityDto};
use crate::api::auth::tokens::{
    ApiTokenDto, MintOwnTokenRequest, MintTokenRequest, MintedTokenDto, TokenSort,
};
use crate::api::forge::connections::{
    AssignConnectionOrgRequest, CapabilityRequirementDto, ConnectionDto, ConnectionOrgDto,
    ConnectionPreflightDto, CreateConnectionRequest, CreatedConnectionDto, GithubAppDto,
    GrantedPermissionDto, ResyncResultDto,
};
use crate::api::forge::repos::{
    AvailableRepoDto, BindRepoRequest, BindRepoResultDto, OrgRepoDto, OrgReposPageDto,
    UnlistedConnectionDto,
};
use crate::api::runs::browse::{
    ArtifactDto, ConsumedDto, StepResultDto, WorkspaceEntryDto, WorkspaceListing,
};
use crate::api::runs::catalog::{
    CatalogEntry, PipelineCatalogResponse, PipelineInterfaceResponse, RefDto, RefsResponse,
};
use crate::api::runs::create::{
    CreateRunRequest, CreateRunResponse, DispatchRequest, PipelineDto, StepDto,
};
use crate::api::runs::gates::{ExternalGateVerdict, GateApprovalDto};
use crate::api::runs::read::{
    AttemptDto, RunListResponse, RunStatusResponse, RunSummaryDto, ServiceStatusDto,
    SnapshotRetentionDto, StepServiceDto, StepStatusDto, WaitingForDto, WaitingGateDto,
};
use crate::api::runs::rerun::{ExpiredInputDto, PlanReasonDto, PlannedStepDto, RerunPlanResponse};
pub use crate::api::runs::results::results_token_message;
use crate::api::runs::run_gate_view::{GateNoteDto, GateResolutionDto};
pub use crate::base::connections_config::connection_credential;
use crate::base::orgs::{note_org, rbac_scope, refuse_reserved_secret_org, secret_err};
pub use crate::base::orgs::{FORGE_CREDENTIALS_ORG, GITHUB_APP_CREDENTIAL_REF};
pub use crate::base::run_facts::trigger_is_fork_code;
pub use crate::exec::secret_executor::resolve_step_secrets;
use crate::govern::gate_rules::RejectGateRequest;
use crate::launch::admission::{CompileErrorDto, CompileErrorResponse};
pub use crate::launch::dispatch::{dispatch_run, dispatch_run_via, DispatchError};
pub use crate::launch::forge_status::drain_forge_statuses;
pub use crate::launch::governance::{fork_policy, ActorLinks, AdmissionPorts};
pub use crate::launch::origin::TriggerError;
pub use crate::launch::persist::DispatchKind;
pub use crate::launch::trigger::{trigger_run_from_event, trigger_runs_from_event, TriggerOutcome};
use api::runs::refused_runs;
pub use api::runs::run_origin;
pub use api::{fork_run_approval, policies, secret_match};
pub use base::{
    config, connections_config, forge_router, library_fetch, metrics, oauth, oidc, people,
    step_path,
};
pub use depot::{depot_expiry, workspaced};
pub use exec::{
    forge_token, infra_observer, log_ledger, log_tail, retention, secret_executor, step_pods,
};
pub use govern::{libraries, org_environments};
pub use launch::{followups, schedules};
pub use logs::log_stream;
pub use scarab_forge::is_reserved_org;
use serve::routes;
pub use serve::{broker, converged};

use scarab_engine::{Clock, Db, DbError, EventKind, RunId, StepId, Timestamp};
use scarab_identity::{Action, Principal};

pub mod api;
pub mod base;
pub mod depot;
pub mod exec;
pub mod govern;
pub mod launch;
pub mod logs;
/// Plugins (ADR-0072, ADR-0086): installations, the CredentialBroker's own
/// listener, PluginApi, endpoints and their OAuth server, the runtime loop.
pub mod plugin;
pub mod serve;
#[doc(hidden)]
pub mod test_support;
pub use serve::routes::route_table;
pub use step_up::guard::RouteEntry;
pub mod step_up;

pub use exec::infra_observer::{live_fences, InfraObserver};
pub use exec::log_ledger::{build_executor_stack, RedactionLedgerExecutor};
pub use exec::log_tail::{pump_log_stream, LogTailer};
pub use exec::secret_executor::SecretInjectingExecutor;
pub use logs::LogService;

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

fn header_str(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

/// The hex SHA-256 of a session id — what a link flow's state cookie carries
/// (ADR-0069 §6) instead of the session id itself.
fn session_hash(sid: &str) -> String {
    scarab_identity::api_token_hash(sid)
}

// ---------------------------------------------------------------------------
// Role bindings (ADR-0049 C2): native grants/revokes + forge-permission import.
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Issued API tokens (ADR-0049 amendment): the credential a machine can hold.
//
// Every client surface for one already existed — `scarab-cli` takes `--token` /
// `SCARAB_TOKEN` and sends a Bearer header, and `authenticate` already exempts
// Bearer from CSRF because such a caller presents its credential explicitly.
// What was missing was a credential that is not a 24h browser session id.
// ---------------------------------------------------------------------------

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
    crate::base::metrics::render(&mut out);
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
        api::auth::login::login,
        api::auth::rbac::search_principals,
        api::auth::login::oauth_login_redirect,
        api::auth::login::oauth_callback,
        api::auth::login::auth_providers,
        api::auth::identities::begin_link_identity,
        api::auth::identities::identity_merge,
        api::auth::identities::confirm_identity_merge,
        api::auth::identities::unlink_identity,
        api::auth::login::logout,
        api::auth::me::me,
        about,
        api::auth::tokens::mint_api_token,
        api::auth::tokens::list_api_tokens,
        api::auth::tokens::revoke_api_token,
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
        api::auth::tokens::mint_own_api_token,
        api::auth::tokens::list_own_api_tokens,
        api::auth::tokens::revoke_own_api_token,
        api::auth::rbac::list_bindings,
        api::auth::rbac::get_member,
        api::auth::rbac::put_binding,
        api::auth::rbac::delete_binding,
        api::auth::rbac::import_bindings,
        api::forge::webhooks::github_webhook,
        api::forge::webhooks::forgejo_webhook,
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
        api::forge::connections::list_connections,
        api::forge::connections::create_connection,
        api::forge::connections::delete_connection,
        api::forge::connections::assign_connection_org,
        api::forge::connections::resync_connection,
        api::forge::connections::connection_preflight,
        api::forge::connections::github_app_info,
        api::forge::repos::available_repos,
        api::forge::repos::org_repos,
        api::forge::repos::bind_repo,
        api::forge::repos::register_repo_webhook,
        api::forge::repos::unbind_repo,
        api::runs::results::ingest_step_results,
        api::runs::create::create_run,
        api::runs::create::dispatch,
        api::runs::catalog::list_refs,
        api::runs::catalog::list_pipelines,
        api::runs::catalog::pipeline_interface,
        api::runs::read::list_runs,
        api::forge::repos::list_projects,
        api::runs::read::list_repo_runs,
        api::runs::read::get_run,
        api::runs::read::get_events,
        api::runs::logs::get_logs,
        api::runs::logs::get_step_logs,
        api::runs::logs::get_step_logs_raw,
        api::runs::logs::get_service_logs_raw,
        api::runs::logs::get_services,
        api::runs::logs::get_service_logs,
        api::runs::attach::attach_step,
        api::runs::attach::debug_pod_step,
        api::runs::rerun::rerun_step,
        api::runs::rerun::retry_step,
        api::runs::rerun::rerun_plan,
        api::runs::rerun::pin_run_snapshots,
        api::runs::rerun::unpin_run_snapshots,
        api::runs::rerun::cancel_run,
        api::runs::browse::list_artifacts,
        api::runs::browse::download_artifact,
        api::runs::browse::get_step_results,
        api::runs::browse::get_attempt_consumed,
        api::runs::browse::list_workspace,
        api::runs::browse::get_workspace_file,
        api::runs::gates::approve_gate,
        api::runs::gates::reject_gate,
        api::runs::gates::release_gate_external,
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
