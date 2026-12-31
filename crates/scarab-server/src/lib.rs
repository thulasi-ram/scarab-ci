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
//! 4. [`step_up`]: the step-up decision, the route table it reads, and
//!    raising and replaying a confirmation request.
//! 5. [`govern`]: libraries, org Environment rules, gate rules.
//! 6. [`plugin`]: Plugin installations, the broker's read proxy, PluginApi
//!    handles, endpoints' limits and the OAuth protocol.
//! 7. [`exec`]: what runs around a Step on the executor, and retention.
//! 8. [`launch`]: admission and everything that starts a Run.
//! 9. [`state`]: [`AppState`], and the slice of it each domain above reads
//!    (`GovernState`, `StepUpState`, `PluginState`, [`LaunchPorts`](launch::ports::LaunchPorts)).
//! 10. [`api`]: the handlers of the public API and the middleware on it.
//! 11. [`serve`]: the route list, the router, the OpenAPI document, the
//!     broker listener, the converged drivers and the event relay.
//!
//! [`depot`] is the Data Depot role; it uses `base` only.
//!
//! This file holds only the modules and, under their old names, the items
//! and modules that callers outside the crate use.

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
pub mod step_up;
#[doc(hidden)]
pub mod test_support;

pub use api::runs::results::results_token_message;
pub use auth::login::{FreshLogin, FRESH_LOGIN_URL};
pub use base::approvers::forge_teams;
pub use base::clock::SystemClock;
pub use base::error::ApiError;
pub use base::orgs::{FORGE_CREDENTIALS_ORG, GITHUB_APP_CREDENTIAL_REF};
pub use base::run_facts::trigger_is_fork_code;
pub use base::{config, forge, library_fetch, metrics, oauth};
pub use depot::{
    borrows as depot_borrows, depot_expiry, run_files, verify as depot_verify, workspaced,
};
pub use exec::infra_observer::{live_fences, InfraObserver};
pub use exec::log_ledger::{build_executor_stack, RedactionLedgerExecutor};
pub use exec::log_tail::LogTailer;
pub use exec::secret_executor::sealed_inputs::reseal_all as reseal_secret_inputs;
pub use exec::secret_executor::{resolve_step_secrets, SecretInjectingExecutor};
pub use exec::{build_sandbox, forge_token, identity_refresh, log_tail, retention, step_pods};
pub use govern::libraries;
pub use launch::dispatch::{dispatch_run, dispatch_run_via, DispatchError};
pub use launch::forge_status::drain_forge_statuses;
pub use launch::given::{
    files::{Claimant, FileRefusal},
    secrets::SecretRefusal,
};
pub use launch::governance::{fork_policy, ActorLinks, AdmissionPorts};
pub use launch::origin::TriggerError;
pub use launch::persist::DispatchKind;
pub use launch::trigger::{trigger_run_from_event, trigger_runs_from_event, TriggerOutcome};
pub use launch::{followups, schedules};
pub use logs::{log_stream, LogService};
pub use serve::openapi::openapi_json;
pub use serve::router::{request_id_middleware, router};
pub use serve::routes::route_table;
pub use serve::{broker, converged, forgejo_hook_move, repository_check};
pub use state::{
    drain_request_tasks, drain_webhook_deliveries, flush_api_token_uses, flush_sign_ins, AppState,
};
pub use step_up::guard::RouteEntry;
