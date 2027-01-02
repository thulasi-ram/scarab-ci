//! The server's state: [`AppState`], what every handler and driver is
//! handed, and the parts of it a domain reads ([`FromRef`] slices).
//!
//! `AppState` keeps every port flat, built with its `with_*` builders. Each
//! domain below this layer takes only the slice it reads (`GovernState`,
//! `StepUpState`, `PluginState`, `LaunchPorts`); this module builds each
//! slice from the whole state, so no layer below names `AppState`.

use std::sync::Arc;

use scarab_engine::{Clock, Db};

use axum::extract::FromRef;

use crate::auth::{AuthPorts, AuthState, AuthStores};
use crate::base::error::ApiError;
use crate::base::forge::connections_config;
use crate::base::{library_fetch, oauth, people};
use crate::depot::run_files::RunFileDepot;
use crate::govern::state::GovernState;
use crate::launch::given::files::FileStorage;
use crate::launch::governance::{ActorLinks, AdmissionPorts};
use crate::launch::ports::LaunchPorts;
use crate::logs::LogService;
use crate::plugin::state::PluginState;
use crate::state::health::DriverHealth;
use crate::step_up::state::StepUpState;
use crate::{auth, plugin, step_up};

/// The converged driver's health, which `/livez` reads.
mod delivery_turns;
mod download_body;
pub mod health;
mod hook_secrets;
mod move_checks;
mod org_visits;
mod request_tasks;
pub mod run_file_deletions;
pub mod step_path;
mod upload_slots;

pub(crate) use delivery_turns::{DeliveryTurns, Turn};
pub use delivery_turns::{
    DELIVERY_SLOTS_PER_ORG, REGISTERED_APP_DELIVERY_SLOTS, WEBHOOK_DELIVERY_SLOTS,
    WEBHOOK_DELIVERY_SLOT_WAIT,
};
pub(crate) use hook_secrets::{AppHookSecretCache, AppHookSecrets, HookSecretCache, Verdict};
use move_checks::MoveChecks;
use org_visits::OrgVisits;
pub(crate) use request_tasks::RequestTasks;
pub use upload_slots::{DownloadLimits, UploadLimits};
pub(crate) use upload_slots::{DownloadSlot, DownloadSlots, NoSlot, UploadSlot, UploadSlots};

/// The cold-tier Workspace-Snapshot retention default, in days — mirrors
/// `config::Config::retention_workspace_days`'s default so a hand-built
/// [`AppState`] and a booted server quote the same promise.
pub const DEFAULT_SNAPSHOT_RETENTION_DAYS: u32 = 14;

/// Shared handler state: the durable store, a clock, and the log pipeline.
#[derive(Clone)]
pub struct AppState {
    pub db: Arc<dyn Db>,
    pub clock: Arc<dyn Clock>,
    pub logs: Arc<LogService>,
    /// HMAC secret for verifying inbound GitHub webhooks (ADR-0032). `None`
    /// disables the ingest endpoint (rejects with 401).
    pub github_webhook_secret: Option<Vec<u8>>,
    /// The server-wide secret the shared `/webhooks/forgejo` verifies with,
    /// kept while hooks made before each Forgejo connection had its own
    /// secret move (flow audit A1). `None` refuses every delivery there;
    /// `/webhooks/forgejo/{connection}` verifies with the connection's own.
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
    /// The sign-in log and this process's counts of refused sign-ins, shared
    /// by every clone of this state; written by [`flush_sign_ins`]. `None` (a
    /// hand-built state): a refused sign-in is only in the server's own log,
    /// and `GET /v1/sign-ins` is empty.
    pub(crate) sign_ins: Option<Arc<auth::sign_ins::SignIns>>,
    /// Issued API tokens (ADR-0049 amendment) — the credential a machine can
    /// hold. `None` leaves `/v1/orgs/{org}/tokens` disabled and makes any
    /// `scarab_pat_…` bearer a 401: an unwired store must refuse tokens, never
    /// fall through to treating one as a session id.
    pub api_tokens: Option<Arc<dyn scarab_identity::ApiTokenStore>>,
    /// Calls by API token not yet added to the stored count (git-bug
    /// a4cb94f). Shared by every clone of this state, so one process counts
    /// once; written by [`flush_api_token_uses`].
    pub api_token_uses: Arc<auth::tokens::ApiTokenUses>,
    /// Org-level Environment governance (ADR-0071 §2, §3, §8): what admits
    /// and governs every Deploy Run — eligibility, effective protection,
    /// privilege grants — at Run creation, at gate approval and at secret
    /// launch. `main.rs` always wires it. `None` is a hand-built state only (a
    /// test or the inline stack): deploys are then admitted as an undefined
    /// environment was before ADR-0071, and the per-repo environment reads
    /// answer 404.
    pub environment_governance: Option<Arc<dyn scarab_project::EnvironmentGovernanceStore>>,
    /// Who maintains which Environment
    /// (`/v1/orgs/{org}/environments/{env}/maintainers`). `None` (a
    /// hand-built state): nobody does, and the routes answer 404.
    pub environment_maintainers: Option<Arc<dyn scarab_project::EnvironmentMaintainerStore>>,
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
    pub driver_health: Option<Arc<DriverHealth>>,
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
    /// The 127.0.0.1 port a test's upstream for each host name listens on:
    /// an exchange's host template is https on the default port, which no
    /// test can bind. Empty, and read only while
    /// `broker_upstream_loopback_allowed` is on.
    pub broker_upstream_loopback_ports: std::collections::BTreeMap<String, u16>,
    /// How often an open read-proxy stream re-reads the kill switch and its
    /// binding (default [`plugin::broker_proxy::KILL_RECHECK_INTERVAL`]).
    pub broker_recheck_interval: std::time::Duration,
    /// The request limits of Plugin endpoints on this replica (ADR-0086 §4).
    pub plugin_endpoint_limits: Arc<plugin::endpoint::PluginEndpointLimits>,
    /// Plugin frame sessions. `None`: no frame can be minted, and every
    /// frame data call is a 401.
    pub frame_sessions: Option<Arc<dyn scarab_plugin::PluginFrameSessionStore>>,
    /// What per-client limits count a request against: the connection's
    /// peer IP, or, from a `SCARAB_TRUSTED_PROXIES` peer, the header named
    /// by `SCARAB_CLIENT_IP_HEADER`.
    pub client_addresses: crate::base::config::ClientAddresses,
    /// The company's own privacy notice (`SCARAB_PRIVACY_NOTICE_URL`), for the
    /// sign-in page.
    pub(crate) privacy_notice_url: Option<String>,
    /// `SCARAB_PLUGIN_FRAME_ORIGIN`: where Plugin frames are served from.
    /// `None`: the web UI's origin.
    pub plugin_frame_origin: Option<String>,
    /// The framed Plugin UI's handle, built once from the fields above, the
    /// UI URL and the login session store ([`AppState::seal_plugin_frames`]).
    /// The router builds it when the server binary has not.
    pub(crate) plugin_frames: Option<Arc<plugin::frame::Frames>>,
    /// Tests only: the base URL every installation's endpoint Service is
    /// reached at, instead of its Service in the plugin namespace. Never set
    /// from configuration.
    pub plugin_endpoint_upstream_override: Option<String>,
    /// The OAuth authorization server's records (ADR-0086 §7). `None`, or
    /// `oauth_refresh_key` `None`: the server is off and its routes 404.
    pub oauth: Option<Arc<dyn scarab_identity::OAuthStore>>,
    /// The key refresh secrets are derived with (`SCARAB_OAUTH_REFRESH_KEY`).
    pub oauth_refresh_key: Option<Arc<Vec<u8>>>,
    /// The readable addresses of Plugin endpoints (ADR-0102). `None`: there
    /// are none, and an org admin can set none.
    pub plugin_endpoint_addresses: Option<Arc<dyn scarab_identity::PluginEndpointAddressStore>>,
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
    /// HMAC secret for external-gate release tokens (ADR-0034). `None` disables
    /// the token-release endpoint (rejects with 404).
    pub gate_token_secret: Option<Vec<u8>>,
    /// Secret store (envelope-encrypted, ADR-0014). `None` disables the secrets
    /// management endpoints.
    pub secrets: Option<Arc<dyn scarab_secrets::SecretProvider>>,
    /// Seals the secret inputs of a dispatch (ADR 0108). `None`: a dispatch
    /// with one is 503.
    pub sealer: Option<Arc<dyn scarab_secrets::Sealer>>,
    /// Cloud identities (ADR-0090). `None` disables
    /// `/v1/orgs/{org}/cloud-identities` (404).
    pub cloud_identities: Option<Arc<dyn scarab_cloud_identity::CloudIdentityStore>>,
    /// The cloud identity signing keys (ADR-0090), loaded from the
    /// `SCARAB_CLOUD_IDENTITY_*` files. `None`: cloud identities are off,
    /// `GET /v1/cloud-identities/trust` answers 404, and a Run that asks for
    /// an identity is refused.
    pub cloud_identity_signer: Option<Arc<scarab_cloud_identity::signing::CloudIdentitySigner>>,
    /// Open step credential exchanges (ADR-0090), which the broker's sign
    /// and passthrough routes read. `None`: both refuse every call.
    pub step_credential_exchanges:
        Option<Arc<dyn scarab_cloud_identity::StepCredentialExchangeStore>>,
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
    /// What signing in gives a person who holds no role (ADR-0111 §1). The
    /// server's start sets it ([`crate::serve::boot`]) from the operator's
    /// value; unset, reading needs a role, as it does for an operator who sets
    /// nothing.
    pub(crate) sign_in_reads: crate::base::config::SignInReads,
    /// Removes a person from the whole install and lets them back in
    /// (ADR-0111 §3). `None` without login, and then the routes answer 404.
    pub(crate) person_access: Option<Arc<oauth::PersonAccess>>,
    /// Deletes the files of one Run early. `None` without Postgres, and then the
    /// routes answer 404.
    pub(crate) run_file_deletions: Option<Arc<run_file_deletions::RunFileDeletions>>,
    /// What an org's repositories set for themselves, read at once.
    pub(crate) repository_settings: Option<Arc<scarab_db_postgres::PostgresDb>>,
    /// How long a new token and a new session last at most (ADR-0111 §6).
    pub(crate) credential_limits: crate::base::config::CredentialLimits,
    /// Whether each sensitive read gets a line in the server's own log.
    pub(crate) access_log: crate::base::config::AccessLog,
    /// `/metrics` has a port of its own, so the API's answers 404 for it.
    pub(crate) metrics_elsewhere: bool,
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
    /// What the startup check of BuildKit's process sandbox found (git-bug
    /// dfa1b5f), for the notice org admins see: set only when it found the
    /// cluster cannot run the sandbox.
    pub build_sandbox_warning: crate::base::config::BuildSandboxWarning,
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
    /// Each org's member groups (`/v1/orgs/{org}/groups`), which an
    /// Environment's approvers may name. `None` (a hand-built state): the
    /// routes answer 404, and an approver entry that names a group is met by
    /// nobody.
    pub member_groups: Option<Arc<dyn scarab_identity::MemberGroupStore>>,
    /// Each org's service accounts (`/v1/orgs/{org}/service-accounts`).
    /// `None` (login not configured, a hand-built state): the routes answer
    /// 404 and their tokens 401.
    pub service_accounts: Option<Arc<dyn scarab_identity::ServiceAccountStore>>,
    /// The Environments and Policies the Helm chart owns, which the pages
    /// show as read-only. `None` (a hand-built state): the chart owns
    /// nothing.
    pub chart_items: Option<Arc<dyn scarab_org_settings::ChartItemStore>>,
    /// The forge teams an org's approvers may name
    /// (`/v1/orgs/{org}/forge-groups`), and what reads their members. `None`
    /// (no login provider, a hand-built state): the routes answer 404, and
    /// an approver entry that names a team is met by nobody.
    pub forge_teams: Option<Arc<crate::base::approvers::forge_teams::ForgeTeams>>,
    /// Each org's Fork Run approval setting (ADR-0086 §9,
    /// `/v1/orgs/{org}/security/fork-run-approval`), which Run creation
    /// reads. `None` (a hand-built state): every org has the default,
    /// `agent_started`, and the setting cannot be changed (PUT 404).
    pub fork_run_approval: Option<Arc<dyn scarab_identity::ForkRunApprovalStore>>,
    /// Diagnoses and their Repairs (git-bug 38f1443,
    /// `/v1/orgs/{org}/diagnoses`). `None` (a hand-built state): a
    /// repository created again on the forge is still refused, but no
    /// Diagnosis is stored and none can be repaired.
    pub diagnoses: Option<Arc<dyn scarab_project::repair::DiagnosisStore>>,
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
    /// The turns webhook deliveries take ([`DeliveryTurns`]): the server's,
    /// and the registered GitHub Apps' share of them, per Org. The shutdown
    /// path waits for them with [`drain_webhook_deliveries`].
    pub(crate) delivery_turns: DeliveryTurns,
    /// The requests this replica finishes when their client goes away: Run
    /// starts with an Idempotency key, and moves of several Projects. The
    /// shutdown path waits for them with [`drain_request_tasks`].
    pub(crate) request_tasks: Arc<RequestTasks>,
    /// The Forgejo connections' webhook secrets this replica read lately,
    /// so a burst of posts with a wrong signature reads the store once.
    pub(crate) hook_secrets: HookSecretCache,
    /// The GitHub Apps Orgs registered (git-bug 0765b19). `None`: none can
    /// be registered, and `/webhooks/github` knows only the server's App.
    pub github_apps: Option<Arc<dyn scarab_forge::GithubAppStore>>,
    /// The server's own GitHub App id (`SCARAB_GITHUB_APP_ID`): a delivery
    /// that names it, or names no App, is verified with
    /// `SCARAB_GITHUB_WEBHOOK_SECRET`. With one set, a delivery that names an
    /// App neither it nor a registration is, is refused.
    pub server_github_app_id: Option<u64>,
    /// The GitHub API a registered App and its connections are called at:
    /// `https://api.github.com`. Set by the deployment (tests point it at a
    /// stub), never by an Org admin.
    pub github_api_base: String,
    /// The registered Apps' webhook secrets this replica read lately.
    pub(crate) app_hook_secrets: AppHookSecretCache,
    /// The last answer, per GitHub connection, to whether its App reaches
    /// its installation, as this replica asked it.
    pub(crate) installation_checks: Arc<crate::base::forge::installation_check::InstallationChecks>,
    /// Who this replica recorded opening which org lately. Written only by
    /// [`AppState::note_org_visit`].
    pub(crate) org_visits: Arc<OrgVisits>,
    /// The Orgs whose Projects this replica is checking for a move.
    pub(crate) move_checks: Arc<MoveChecks>,
    /// The upload endpoint's limits and the slots in use on this replica.
    /// Set with [`with_upload_limits`](AppState::with_upload_limits).
    pub(crate) uploads: Arc<UploadSlots>,
    /// File downloads' own slots on this replica. Set with
    /// [`with_download_limits`](AppState::with_download_limits).
    pub(crate) downloads: Arc<DownloadSlots>,
    /// Stores a dispatch's file inputs in the Data Depot (ADR 0096 §3).
    /// `None`: a dispatch naming an Upload is 503.
    pub(crate) run_file_depot: Option<Arc<RunFileDepot>>,
}

/// Wait, at most `wait`, for every webhook delivery task to end, and return
/// how many were still running when the wait ended. The shutdown path calls
/// it after the HTTP server stopped: a delivery whose forge stopped waiting
/// runs in a task nothing else waits for, and its try holds the delivery
/// until it ends or its lease lapses.
pub async fn drain_webhook_deliveries(st: &AppState, wait: std::time::Duration) -> usize {
    st.delivery_turns.drain(wait).await
}

/// Wait, at most `wait`, for every request that is finished without its
/// client to end, and return how many were still running when the wait ended:
/// starts of a Run with an Idempotency key, and moves of several Projects. A
/// start that is lost leaves its Run half created, and the Run holds the key
/// until the leader's sweep ends it.
pub async fn drain_request_tasks(st: &AppState, wait: std::time::Duration) -> usize {
    st.request_tasks.drain(wait).await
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
            sign_ins: None,
            api_tokens: None,
            api_token_uses: Arc::default(),
            environment_governance: None,
            environment_maintainers: None,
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
            broker_upstream_loopback_ports: Default::default(),
            broker_recheck_interval: plugin::broker_proxy::KILL_RECHECK_INTERVAL,
            plugin_endpoint_limits: Arc::default(),
            frame_sessions: None,
            client_addresses: Default::default(),
            privacy_notice_url: None,
            plugin_frame_origin: None,
            plugin_frames: None,
            plugin_endpoint_upstream_override: None,
            oauth: None,
            oauth_refresh_key: None,
            plugin_endpoint_addresses: None,
            plugin_tokens: None,
            plugin_api_tokens: None,
            plugin_policy: Arc::new(plugin::policy::PluginPolicy::off()),
            secret_coverage: None,
            gate_token_secret: None,
            secrets: None,
            sealer: None,
            cloud_identities: None,
            cloud_identity_signer: None,
            step_credential_exchanges: None,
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
            sign_in_reads: crate::base::config::SignInReads::default(),
            person_access: None,
            run_file_deletions: None,
            repository_settings: None,
            credential_limits: crate::base::config::CredentialLimits::default(),
            access_log: crate::base::config::AccessLog::default(),
            metrics_elsewhere: false,
            public_url: "http://localhost:8080".into(),
            ui_url: None,
            server_facts: ServerFacts::started_now(),
            build_sandbox_warning: Default::default(),
            credential_overrides: Arc::new(connections_config::CredentialOverrides::new()),
            snapshot_retention_days: DEFAULT_SNAPSHOT_RETENTION_DAYS,
            step_up: step_up::StepUpPolicy::Off,
            security_events: None,
            leak_check_limits: None,
            member_groups: None,
            service_accounts: None,
            chart_items: None,
            forge_teams: None,
            fork_run_approval: None,
            diagnoses: None,
            author_overlay: scarab_executor_k8s::AuthorOverlayConfig::default(),
            placement: None,
            delivery_turns: DeliveryTurns::default(),
            request_tasks: Arc::default(),
            hook_secrets: Default::default(),
            github_apps: None,
            server_github_app_id: None,
            github_api_base: crate::base::orgs::GITHUB_API_BASE.to_string(),
            app_hook_secrets: Default::default(),
            installation_checks: Arc::default(),
            org_visits: Arc::default(),
            move_checks: Arc::default(),
            uploads: Arc::default(),
            downloads: Arc::default(),
            run_file_depot: None,
        }
    }

    /// The registry of GitHub Apps Orgs registered (git-bug 0765b19).
    pub fn with_github_apps(mut self, store: Arc<dyn scarab_forge::GithubAppStore>) -> Self {
        self.github_apps = Some(store);
        self
    }

    /// The server's own GitHub App id (`SCARAB_GITHUB_APP_ID`).
    pub fn with_server_github_app_id(mut self, app_id: Option<u64>) -> Self {
        self.server_github_app_id = app_id;
        self
    }

    /// The GitHub API registered Apps are called at (tests: a stub).
    pub fn with_github_api_base(mut self, base: impl Into<String>) -> Self {
        self.github_api_base = base.into().trim_end_matches('/').to_string();
        self
    }

    /// Let registered Apps' deliveries hold at most `count` turns at once,
    /// one Org's at most `per_org`, each waiting at most `wait` for one.
    pub fn with_registered_app_delivery_slots(
        mut self,
        count: u32,
        per_org: u32,
        wait: std::time::Duration,
    ) -> Self {
        self.delivery_turns = self.delivery_turns.with_app_share(count, per_org, wait);
        self
    }

    /// Read a registered App's webhook secrets again, after a delivery that
    /// does not verify, once the last read is `after` old (two seconds by
    /// default).
    pub fn with_app_hook_reread_after(mut self, after: std::time::Duration) -> Self {
        self.app_hook_secrets = AppHookSecretCache::new(after);
        self
    }

    /// Run at most `count` webhook deliveries at once, and answer 503 to a
    /// delivery that waited `wait` for a turn. [`AppState::new`] sets
    /// [`WEBHOOK_DELIVERY_SLOTS`] and [`WEBHOOK_DELIVERY_SLOT_WAIT`].
    pub fn with_webhook_delivery_slots(mut self, count: u32, wait: std::time::Duration) -> Self {
        self.delivery_turns = self.delivery_turns.with_server(count, wait);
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

    /// Keep the maintainers of Environments in `store`
    /// ([`AppState::environment_maintainers`]).
    pub fn with_environment_maintainers(
        mut self,
        store: Arc<dyn scarab_project::EnvironmentMaintainerStore>,
    ) -> Self {
        self.environment_maintainers = Some(store);
        self
    }

    /// Keep each org's member groups in `store`
    /// ([`AppState::member_groups`]).
    pub fn with_member_groups(mut self, store: Arc<dyn scarab_identity::MemberGroupStore>) -> Self {
        self.member_groups = Some(store);
        self
    }

    /// Keep each org's service accounts in `store`
    /// ([`AppState::service_accounts`]).
    pub fn with_service_accounts(
        mut self,
        store: Arc<dyn scarab_identity::ServiceAccountStore>,
    ) -> Self {
        self.service_accounts = Some(store);
        self
    }

    /// Read what the Helm chart owns from `store`
    /// ([`AppState::chart_items`]).
    pub fn with_chart_items(mut self, store: Arc<dyn scarab_org_settings::ChartItemStore>) -> Self {
        self.chart_items = Some(store);
        self
    }

    /// Let approvers name forge teams, read by `teams`
    /// ([`AppState::forge_teams`]).
    pub fn with_forge_teams(
        mut self,
        teams: Arc<crate::base::approvers::forge_teams::ForgeTeams>,
    ) -> Self {
        self.forge_teams = Some(teams);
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

    /// Keep Diagnoses in `store` ([`AppState::diagnoses`]).
    pub fn with_diagnoses(
        mut self,
        store: Arc<dyn scarab_project::repair::DiagnosisStore>,
    ) -> Self {
        self.diagnoses = Some(store);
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

    /// Take secret inputs in a dispatch, sealed by `sealer`: the one the
    /// executor opens them with.
    pub fn with_sealer(mut self, sealer: Arc<dyn scarab_secrets::Sealer>) -> Self {
        self.sealer = Some(sealer);
        self
    }

    /// Turn cloud identities on: sign their credentials with `signer` and
    /// export its public material.
    pub fn with_cloud_identity_signer(
        mut self,
        signer: Arc<scarab_cloud_identity::signing::CloudIdentitySigner>,
    ) -> Self {
        self.cloud_identity_signer = Some(signer);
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
    pub fn with_driver_health(mut self, health: Arc<DriverHealth>) -> Self {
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
            cloud_identities: self.cloud_identities.as_deref(),
            cloud_identity_signer: self.cloud_identity_signer.as_deref(),
            secrets: self.secrets.as_deref(),
            file_storage: self.file_storage(),
            sealer: self.sealer.as_deref(),
        }
    }

    /// A slot on this replica for one file `person` holds in memory: an
    /// upload being read, or a dispatch whose file inputs are being stored.
    /// 429 when the person holds as many as allowed, 503 when the replica
    /// does, each with `Retry-After`.
    pub(crate) fn take_upload_slot(&self, person: &str) -> Result<UploadSlot, ApiError> {
        self.uploads.try_take(person).map_err(|no| match no {
            NoSlot::Person(n) => ApiError::SlotBusy {
                status: axum::http::StatusCode::TOO_MANY_REQUESTS,
                message: format!(
                    "you have {n} files in progress on this server; wait for one to finish"
                ),
            },
            NoSlot::Replica => ApiError::SlotBusy {
                status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
                message: "this server is handling as many files as it allows; try again shortly"
                    .into(),
            },
        })
    }

    /// A slot on this replica for one file download `person` reads: 429
    /// when the person has as many in progress as allowed, 503 when the
    /// replica does. Apart from [`take_upload_slot`](Self::take_upload_slot),
    /// so downloads never use up uploads' slots.
    pub(crate) fn take_download_slot(&self, person: &str) -> Result<DownloadSlot, ApiError> {
        self.downloads
            .try_take(person)
            .map_err(|no| download_slot_busy(no, "file downloads"))
    }

    /// A slot on this replica for one artifact or workspace file download
    /// `person` reads (git-bug b2ce2d6), answered as
    /// [`take_download_slot`](Self::take_download_slot) answers, from
    /// counts of its own ([`DownloadLimits::browse_per_person`]).
    pub(crate) fn take_browse_download_slot(&self, person: &str) -> Result<DownloadSlot, ApiError> {
        self.downloads
            .try_take_browse(person)
            .map_err(|no| download_slot_busy(no, "artifact and workspace file downloads"))
    }

    /// Where a dispatch's file inputs are read and stored: the object
    /// store Uploads are staged in and the Data Depot. `None` unless both
    /// are wired. A Run's file is read back through
    /// [`run_file_reader`](Self::run_file_reader), which only `{"from_run"}`
    /// needs.
    fn file_storage(&self) -> Option<FileStorage<'_>> {
        Some(FileStorage::new(
            self.artifact_store.as_deref()?,
            self.run_file_depot.as_deref()?,
            self.run_file_reader(),
            self.uploads.limits.max_bytes,
        ))
    }

    /// The store a Run's stored file is read from: the widening store when
    /// one is wired, which reports a Data Depot outage as an error, else
    /// the workspace store. `None` when neither is.
    pub(crate) fn run_file_reader(&self) -> Option<&dyn scarab_storage::Cas> {
        self.widening_cas
            .as_deref()
            .or(self.workspace_cas.as_deref())
    }

    /// What a launch driver that runs on its own reads ([`LaunchPorts`]):
    /// the cron scheduler and the upstream follow-up drain.
    pub fn launch_ports(&self) -> LaunchPorts {
        LaunchPorts {
            db: self.db.clone(),
            clock: self.clock.clone(),
            forge: self.forge.clone(),
            schedules: self.schedules.clone(),
            connections: self.connections.clone(),
            governance: self.environment_governance.clone(),
            policies: self.policies.clone(),
            libraries: self.libraries.clone(),
            plugins: self.plugins.clone(),
            identities: self.identities.clone(),
            providers: self.oauth_providers.clone(),
            author_overlay: self.author_overlay.clone(),
            placement: self.placement.clone(),
            fork_run_approval: self.fork_run_approval.clone(),
            cloud_identities: self.cloud_identities.clone(),
            cloud_identity_signer: self.cloud_identity_signer.clone(),
            secrets: self.secrets.clone(),
            diagnoses: self.diagnoses.clone(),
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

    /// Enable the cloud identity endpoints (ADR-0090).
    pub fn with_cloud_identities(
        mut self,
        store: Arc<dyn scarab_cloud_identity::CloudIdentityStore>,
    ) -> Self {
        self.cloud_identities = Some(store);
        self
    }

    /// Let the broker's step credential routes read open exchanges from
    /// `store` (ADR-0090).
    pub fn with_step_credential_exchanges(
        mut self,
        store: Arc<dyn scarab_cloud_identity::StepCredentialExchangeStore>,
    ) -> Self {
        self.step_credential_exchanges = Some(store);
        self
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

    /// Keep the readable addresses of Plugin endpoints in `store`.
    pub fn with_plugin_endpoint_addresses(
        mut self,
        store: Arc<dyn scarab_identity::PluginEndpointAddressStore>,
    ) -> Self {
        self.plugin_endpoint_addresses = Some(store);
        self
    }

    /// Reach every installation's endpoint at `base` instead of its Service:
    /// for a test whose fake Plugin listens on the host. Never set by
    /// configuration.
    pub fn with_plugin_endpoint_upstream(mut self, base: impl Into<String>) -> Self {
        self.plugin_endpoint_upstream_override = Some(base.into());
        self
    }

    /// Keep Plugin frame sessions in `store`.
    pub fn with_frame_sessions(
        mut self,
        store: Arc<dyn scarab_plugin::PluginFrameSessionStore>,
    ) -> Self {
        self.frame_sessions = Some(store);
        self
    }

    /// Count per-client limits against the client address `addresses`
    /// reads (`SCARAB_CLIENT_IP_HEADER` from a `SCARAB_TRUSTED_PROXIES`
    /// peer) instead of the connection's peer IP, and write it down where
    /// `addresses` says so (`SCARAB_AUDIT_CLIENT_ADDRESS`).
    pub fn with_client_addresses(
        mut self,
        addresses: crate::base::config::ClientAddresses,
    ) -> Self {
        self.client_addresses = addresses;
        self
    }

    /// Link to `url` from the sign-in page.
    pub fn with_privacy_notice(mut self, url: Option<String>) -> Self {
        self.privacy_notice_url = url;
        self
    }

    /// Serve Plugin frames from `origin` (a bare `scheme://host[:port]`)
    /// instead of the web UI's origin.
    pub fn with_plugin_frame_origin(mut self, origin: impl Into<String>) -> Self {
        self.plugin_frame_origin = Some(origin.into());
        self
    }

    /// Build the framed Plugin UI's handle from what is set now: where
    /// frames are served from, the UI URL, the frame session store and the
    /// login session store. Call it after every other builder. `Err` when
    /// the UI URL or the frame origin is not an `http(s)` origin: the
    /// server binary does not start then.
    pub fn seal_plugin_frames(mut self) -> Result<Self, String> {
        self.plugin_frames = Some(Arc::new(self.build_plugin_frames()?));
        Ok(self)
    }

    fn build_plugin_frames(&self) -> Result<plugin::frame::Frames, String> {
        let origins =
            plugin::frame::FrameOrigins::new(self.plugin_frame_origin.as_deref(), self.ui_url())?;
        Ok(plugin::frame::Frames::new(
            origins,
            self.frame_sessions.clone(),
            self.sessions.is_some(),
        ))
    }

    /// The framed Plugin UI's handle. A state no one sealed (a test that
    /// calls a handler without the router) gets one built now.
    pub(crate) fn plugin_frames(&self) -> Arc<plugin::frame::Frames> {
        match &self.plugin_frames {
            Some(frames) => frames.clone(),
            None => Arc::new(
                self.build_plugin_frames()
                    .unwrap_or_else(|e| panic!("plugin frames: {e}")),
            ),
        }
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

    /// Resolve each host name of `ports` to that port on 127.0.0.1, when
    /// loopback is allowed ([`Self::with_broker_upstream_loopback_allowed`]);
    /// ignored otherwise. For a test whose fake upstreams stand in for named
    /// hosts; never set by configuration.
    pub fn with_broker_upstream_loopback_ports(
        mut self,
        ports: std::collections::BTreeMap<String, u16>,
    ) -> Self {
        self.broker_upstream_loopback_ports = ports;
        self
    }

    /// How often an open read-proxy stream re-checks the kill switch and
    /// its binding (default [`plugin::broker_proxy::KILL_RECHECK_INTERVAL`]).
    /// A test shortens it so a cut arrives in milliseconds; never set by
    /// configuration.
    pub fn with_broker_recheck_interval(mut self, interval: std::time::Duration) -> Self {
        self.broker_recheck_interval = interval;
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

    /// Set the shared Forgejo endpoint's secret (from `SCARAB_FORGEJO_WEBHOOK_SECRET`).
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

    /// Record refused sign-ins in `log` and read it at `GET /v1/sign-ins`. The
    /// session store of [`with_auth`](AppState::with_auth) writes the sign-ins
    /// and sign-outs there.
    pub fn with_sign_ins(mut self, log: Arc<dyn scarab_identity::SignInLog>) -> Self {
        self.sign_ins = Some(Arc::new(auth::sign_ins::SignIns::new(log)));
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

    /// The upload endpoint's limits (`SCARAB_FILE_PARAM_MAX_BYTES` and the
    /// counts in [`UploadLimits`]). Uploads are stored in the
    /// [`artifact store`](Self::with_artifact_store); without one the
    /// endpoint answers 503.
    pub fn with_upload_limits(mut self, limits: UploadLimits) -> Self {
        self.uploads = Arc::new(UploadSlots::new(limits));
        self
    }

    /// How many file downloads one person, and this replica, may have in
    /// progress, and how long a client has to read one ([`DownloadLimits`]).
    pub fn with_download_limits(mut self, limits: DownloadLimits) -> Self {
        self.downloads = Arc::new(DownloadSlots::new(limits));
        self
    }

    /// Store a dispatch's file inputs in the Data Depot `depot` (ADR 0096
    /// §3). With no Depot, or no [artifact store](Self::with_artifact_store)
    /// to read Uploads from, a dispatch naming an Upload is 503.
    pub fn with_run_file_depot(mut self, depot: Option<Arc<RunFileDepot>>) -> Self {
        self.run_file_depot = depot;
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

    /// Who an Environment's approvers are.
    pub(crate) fn approvers(&self) -> crate::base::approvers::Approvers<'_> {
        crate::base::approvers::Approvers {
            identities: self.identities.as_deref(),
            groups: self.member_groups.as_deref(),
            log: self.security_events.as_deref(),
            teams: self.forge_teams.as_deref(),
        }
    }

    /// `rules` for gate `step` of `run`: where they refuse self-approval, with
    /// who asked for it (ADR 0112). Nothing is read where they allow it.
    pub(crate) async fn for_whoever_asked(
        &self,
        rules: scarab_project::ApproverRules,
        run: &scarab_engine::RunId,
        step: &scarab_engine::StepId,
    ) -> Result<scarab_project::ApproverRules, scarab_engine::DbError> {
        if !rules.refuses_self_approval() {
            return Ok(rules);
        }
        let gate = (run.clone(), step.clone());
        let asked = self.who_asked(std::slice::from_ref(&gate)).await?;
        Ok(asked.into_iter().fold(rules, |r, asked| r.asked_by(asked)))
    }

    /// Who asked for each of `gates`, in order, read together.
    pub(crate) async fn who_asked(
        &self,
        gates: &[(scarab_engine::RunId, scarab_engine::StepId)],
    ) -> Result<Vec<scarab_project::AskedBy>, scarab_engine::DbError> {
        let identities = self.identities.as_deref();
        crate::base::approvers::asked_by::asked_at_gates(self.db.as_ref(), identities, gates).await
    }

    /// [`for_whoever_asked`](Self::for_whoever_asked) with the Run's `events`
    /// at hand, for rules that refuse self-approval.
    pub(crate) async fn asked_in(
        &self,
        rules: scarab_project::ApproverRules,
        run: &scarab_engine::RunId,
        events: &[scarab_engine::EventKind],
        step: &scarab_engine::StepId,
    ) -> Result<scarab_project::ApproverRules, scarab_engine::DbError> {
        let identities = self.identities.as_deref();
        let asked = crate::base::approvers::asked_by::asked_at_gate(
            self.db.as_ref(),
            identities,
            run,
            events,
            step,
        );
        Ok(rules.asked_by(asked.await?))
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

    /// Where the startup check of BuildKit's process sandbox keeps what org
    /// admins are told (git-bug dfa1b5f).
    pub fn with_build_sandbox_warning(
        mut self,
        warning: crate::base::config::BuildSandboxWarning,
    ) -> Self {
        self.build_sandbox_warning = warning;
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

    /// What signing in gives a person who holds no role (ADR-0111 §1).
    pub fn with_sign_in_reads(mut self, reads: crate::base::config::SignInReads) -> Self {
        self.sign_in_reads = reads;
        self
    }

    /// Remove people from the whole install, and restore them (ADR-0111 §3).
    pub fn with_person_access(mut self, access: Arc<oauth::PersonAccess>) -> Self {
        self.person_access = Some(access);
        self
    }

    /// Let an admin delete the files of one Run early.
    pub fn with_run_file_deletions(
        mut self,
        deletions: run_file_deletions::RunFileDeletions,
    ) -> Self {
        self.run_file_deletions = Some(Arc::new(deletions));
        self
    }

    /// What repositories set differently from their org is read from `db`.
    pub fn with_repository_settings(mut self, db: Arc<scarab_db_postgres::PostgresDb>) -> Self {
        self.repository_settings = Some(db);
        self
    }

    /// How long a new token and a new session last at most (ADR-0111 §6).
    pub fn with_credential_limits(mut self, limits: crate::base::config::CredentialLimits) -> Self {
        self.credential_limits = limits;
        self
    }

    /// Whether each sensitive read gets a line in the server's own log
    /// (`SCARAB_ACCESS_LOG`).
    pub fn with_access_log(mut self, access_log: crate::base::config::AccessLog) -> Self {
        self.access_log = access_log;
        self
    }

    /// `/metrics` is served on a port of its own
    /// ([`metrics_listener`](crate::serve::metrics_listener)), and no longer
    /// with the API.
    pub fn with_metrics_elsewhere(mut self) -> Self {
        self.metrics_elsewhere = true;
        self
    }

    /// The sign-in provider `id` names, or the default
    /// ([`auth::login::sign_in_provider`]).
    pub(crate) fn sign_in_provider(
        &self,
        id: Option<&str>,
    ) -> Result<Option<&Arc<oauth::OAuthAuthenticator>>, ApiError> {
        auth::login::sign_in_provider(&self.oauth_providers, id)
    }

    /// The configured provider `id` names, link-only ones included
    /// ([`auth::login::oauth_provider`]).
    pub(crate) fn oauth_provider(
        &self,
        id: &str,
    ) -> Result<&Arc<oauth::OAuthAuthenticator>, ApiError> {
        auth::login::oauth_provider(&self.oauth_providers, id)
    }

    /// The ids of the providers people sign in with: an unlink must leave
    /// an identity on one of them.
    pub(crate) fn sign_in_provider_ids(&self) -> Vec<&str> {
        self.oauth_providers
            .iter()
            .filter(|p| p.login())
            .map(|p| p.provider_id())
            .collect()
    }

    /// How `subject` logs in again fresh ([`auth::login::fresh_login`]).
    pub async fn fresh_login(&self, subject: &str) -> auth::login::FreshLogin {
        auth::login::fresh_login(&self.auth_ports(), subject).await
    }
}

impl AuthState for AppState {
    fn auth_ports(&self) -> AuthPorts<'_> {
        AuthPorts {
            clock: self.clock.as_ref(),
            sessions: self.sessions.as_deref(),
            api_tokens: self.api_tokens.as_deref(),
            service_accounts: self.service_accounts.as_deref(),
            api_token_uses: &self.api_token_uses,
            rbac: self.rbac.as_deref(),
            identities: self.identities.as_deref(),
            oauth_providers: &self.oauth_providers,
            sign_in_reads: self.sign_in_reads,
        }
    }
}

impl AppState {
    /// The stores authentication reads, owned, for a slice to carry.
    fn auth_stores(&self) -> AuthStores {
        AuthStores::new(
            self.clock.clone(),
            self.sessions.clone(),
            self.api_tokens.clone(),
            self.service_accounts.clone(),
            self.api_token_uses.clone(),
            self.rbac.clone(),
            self.identities.clone(),
            self.oauth_providers.clone(),
            self.sign_in_reads,
        )
    }
}

impl FromRef<AppState> for GovernState {
    fn from_ref(st: &AppState) -> Self {
        GovernState {
            auth: st.auth_stores(),
            db: st.db.clone(),
            clock: st.clock.clone(),
            identities: st.identities.clone(),
            connections: st.connections.clone(),
            forge: st.forge.clone(),
            forge_adapters: st.forge_adapters.clone(),
            libraries: st.libraries.clone(),
            library_fetcher: st.library_fetcher.clone(),
            environment_governance: st.environment_governance.clone(),
            environment_maintainers: st.environment_maintainers.clone(),
            org_environments: st.org_environments.clone(),
            member_groups: st.member_groups.clone(),
            chart_items: st.chart_items.clone(),
            forge_teams: st.forge_teams.clone(),
            security_events: st.security_events.clone(),
            secrets: st.secrets.clone(),
            cloud_identities: st.cloud_identities.clone(),
            policies: st.policies.clone(),
        }
    }
}

impl FromRef<AppState> for StepUpState {
    fn from_ref(st: &AppState) -> Self {
        StepUpState {
            auth: st.auth_stores(),
            clock: st.clock.clone(),
            step_up: st.step_up.clone(),
            security_events: st.security_events.clone(),
            identities: st.identities.clone(),
            rbac: st.rbac.clone(),
            build_sandbox_warning: st.build_sandbox_warning.clone(),
        }
    }
}

impl FromRef<AppState> for PluginState {
    fn from_ref(st: &AppState) -> Self {
        PluginState {
            auth: st.auth_stores(),
            db: st.db.clone(),
            clock: st.clock.clone(),
            identities: st.identities.clone(),
            api_tokens: st.api_tokens.clone(),
            secrets: st.secrets.clone(),
            sealer: st.sealer.clone(),
            plugins: st.plugins.clone(),
            plugin_policy: st.plugin_policy.clone(),
            credential_limits: st.credential_limits,
            plugin_api_tokens: st.plugin_api_tokens.clone(),
            delegated_calls: st.delegated_calls.clone(),
            plugin_endpoint_limits: st.plugin_endpoint_limits.clone(),
            client_addresses: st.client_addresses.clone(),
            upstream: plugin::upstream::PluginUpstream::new(
                st.plugin_endpoint_upstream_override.clone(),
                st.plugin_policy.namespace.clone(),
            ),
            frames: st.plugin_frames(),
            oauth: st.oauth.clone(),
            oauth_refresh_key: st.oauth_refresh_key.clone(),
            plugin_endpoint_addresses: st.plugin_endpoint_addresses.clone(),
            connections: st.connections.clone(),
            forge: st.forge.clone(),
            forge_adapters: st.forge_adapters.clone(),
            library_fetcher: st.library_fetcher.clone(),
            environment_governance: st.environment_governance.clone(),
            libraries: st.libraries.clone(),
            public_url: st.public_url.clone(),
            ui_url: st.ui_url().to_string(),
        }
    }
}

/// Write every call this process has counted and not yet stored
/// ([`ApiTokenUses::flush`](crate::auth::tokens::ApiTokenUses::flush)). The server binary calls this every minute and
/// at shutdown.
pub async fn flush_api_token_uses(st: &AppState) {
    st.api_token_uses.flush(st.api_tokens.as_deref()).await;
}

/// Write the refused sign-ins this process has only counted: those whose hour
/// is over, or all of them when the server is `stopping`. The server binary
/// calls this beside [`flush_api_token_uses`].
pub async fn flush_sign_ins(st: &AppState, stopping: bool) {
    if let Some(sign_ins) = &st.sign_ins {
        sign_ins.flush(st.clock.now().await.0, stopping).await;
    }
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

/// A download refused for want of a slot: 429 when the person has as many
/// `what` in progress as allowed, 503 when the replica does. Both carry
/// `Retry-After` ([`ApiError::SlotBusy`]).
fn download_slot_busy(no: NoSlot, what: &str) -> ApiError {
    match no {
        NoSlot::Person(n) => ApiError::SlotBusy {
            status: axum::http::StatusCode::TOO_MANY_REQUESTS,
            message: format!(
                "you have {n} {what} in progress on this server; wait for one to finish"
            ),
        },
        NoSlot::Replica => ApiError::SlotBusy {
            status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
            message: "this server is sending as many files as it allows; try again shortly".into(),
        },
    }
}
