//! # scarab-server — the dogfooded REST API + composition root.
//!
//! Code-first `axum` + `utoipa` (ADR-0012): the Rust request/response types are
//! the source of truth and OpenAPI is generated from them. The pipeline request
//! schema **is** the IR subset (ADR-0009) —
//! [`PipelineDto`](api::runs::create::PipelineDto) and
//! [`StepDto`](api::runs::create::StepDto) mirror `scarab_pipeline`'s
//! `PipelineIr`/`StepSpec`, so the one type system runs from IR → API →
//! generated clients. SSE (not WebSockets) carries server→client streams
//! (ADR-0012); `/logs` tails the run's append-only event log (ADR-0013).
//!
//! Handlers speak only the `Db` port, so the same code serves any adapter.
//!
//! ## Layers
//!
//! Each directory uses only the ones listed before it:
//!
//! 1. [`base`]: config, metrics, org and scope rules, forge connections,
//!    the API error.
//! 2. [`logs`]: the log service and its streams.
//! 3. [`auth`]: who a request is from, and whether they may act.
//! 4. [`step_up`]: the step-up guard, its service and its API.
//! 5. [`govern`]: libraries, org Environments, gate rules.
//! 6. [`plugin`]: Plugin installations, the broker proxy, endpoints.
//! 7. [`exec`]: what runs around a Step on the executor, and retention.
//! 8. [`launch`]: admission and everything that starts a Run.
//! 9. [`api`]: the handlers of the public API.
//! 10. [`serve`]: the route list, the router, the OpenAPI document, the
//!     broker listener and the converged drivers.
//!
//! [`depot`] is the Data Depot role; it uses `base` only.
//!
//! This file holds what every layer shares and what therefore cannot sit in
//! one of them: [`AppState`] (its fields name types of several layers). It
//! also re-exports, under their old names, the items and modules that
//! callers outside the crate use.

pub use crate::api::runs::results::results_token_message;
pub use crate::base::connections_config::connection_credential;
pub use crate::base::orgs::{FORGE_CREDENTIALS_ORG, GITHUB_APP_CREDENTIAL_REF};
pub use crate::base::run_facts::trigger_is_fork_code;
pub use crate::exec::secret_executor::resolve_step_secrets;
pub use crate::launch::dispatch::{dispatch_run, dispatch_run_via, DispatchError};
pub use crate::launch::forge_status::drain_forge_statuses;
pub use crate::launch::governance::{fork_policy, ActorLinks, AdmissionPorts};
pub use crate::launch::origin::TriggerError;
pub use crate::launch::persist::DispatchKind;
pub use crate::launch::trigger::{trigger_run_from_event, trigger_runs_from_event, TriggerOutcome};
pub use crate::serve::openapi::{openapi_json, ApiDoc};
pub use crate::serve::router::{request_id_middleware, router};
pub use api::runs::run_origin;
pub use api::{fork_run_approval, policies, secret_match};
pub use auth::login::FRESH_LOGIN_URL;
pub use base::clock::SystemClock;
pub use base::error::ApiError;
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
/// Org names Scarab keeps for itself: every `_`-prefixed name. Its own
/// credential scopes live there — [`FORGE_CREDENTIALS_ORG`] and
/// [`plugin::store::PLUGIN_CONNECTION_CREDENTIALS_ORG`] — so no Project is homed in
/// one (it would inherit those secrets; the registry's `bind_repo` refuses it
/// on every path), no plugin is installed into one, and `/v1/secrets`
/// reaches only `_forge` among them (git-bug 97223c7).
pub use scarab_forge::is_reserved_org;
pub use serve::{broker, converged};

pub mod api;
/// Who a request is from, and whether they may act (ADR-0049).
pub mod auth;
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
/// The server's state and the slices of it each domain reads.
pub mod state;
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
pub use state::{
    drain_webhook_deliveries, flush_api_token_uses, AppState, ServerFacts,
    DEFAULT_SNAPSHOT_RETENTION_DAYS, WEBHOOK_DELIVERY_SLOTS, WEBHOOK_DELIVERY_SLOT_WAIT,
};
