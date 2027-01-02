//! The CredentialBroker's plugin-facing router (ADR-0072 §5, §11): the one
//! place a Plugin's network can reach, served on its **own listener**
//! (`SCARAB_BROKER_ADDR`), never beside the public API — so the public
//! surface and the UI stay unreachable from a plugin Pod, and this router is
//! not in the public OpenAPI document.
//!
//! It serves identity (`whoami`) and the read proxy over PluginConnections
//! ([`crate::plugin::broker_proxy`], slice d3). Report ingest went with the
//! Deployment record (ADR-0074). It also serves the three gate API routes a
//! plugin that resolves gates calls ([`crate::api::plugin::gates`], ADR-0076 §7),
//! at their public API paths, and PluginApi ([`crate::plugin::api`], its
//! middleware [`crate::api::plugin::api`]; ADR-0086
//! §4): the public API's routes a plugin calls for one caller, each with a
//! DelegatedCallerHandle.
//!
//! Every route but `healthz` goes through [`authenticate_plugin`]: the
//! token is verified ([`PluginTokenVerifier`]), its ServiceAccount mapped to
//! a PluginInstallation **by id**, and that installation's kill switch read
//! from the database **on every request** — a cached token verdict can never
//! delay a kill. The installation (and so the org) comes only from that
//! mapping, never from anything the plugin sends.
//!
//! **A plugin cannot starve the control plane** (red-team F-1):
//! - the broker reads and writes through its own small pool
//!   ([`AppState::broker_plugins`]); exhausted, it answers 503 + Retry-After
//!   and the API, the engine and the kill switch never notice;
//! - the read proxy takes a permit before it reads anything
//!   ([`broker_proxy::take_permit`]): its connection's, or for a connection
//!   it has none of yet, one request of the installation's budget.
//!
//! A plugin is an untrusted caller, so a 500 never carries internal error
//! text to it: [`scrub_internal_errors`] logs the detail under the request
//! id and answers with the id alone.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, FromRef, MatchedPath, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Extension, Json, Router};
use serde::Serialize;
use sha2::{Digest, Sha256};

use scarab_plugin::{
    installation_id_of_service_account, InstallationState, PluginCapability, PluginStore,
    PluginStoreError, PluginTokenVerifier, TokenRejected, VerifiedServiceAccount,
};

use crate::auth::access_log::recorded;
use crate::base::error::ApiError;
use crate::plugin::broker_proxy;
use crate::plugin::caller::{PluginCaller, BROKER_PREFIX};
use crate::plugin::state::PluginState;
use crate::plugin::store::plugin_store_api_error;
use crate::serve::nul_text::refuse_nul;
use crate::state::AppState;
use crate::step_up::guard::{route_entry, sensitive_read};

/// The broker's request body cap. The read proxy forwards reads only, so a
/// plugin has no reason to send a large body.
pub const BROKER_BODY_LIMIT_BYTES: usize = 8 * 1024 * 1024;

/// The broker's own pool: a few connections, and a short wait for one —
/// exhausted, the broker answers 503 rather than queue requests the plugin
/// will retry anyway (red-team F-1).
pub const BROKER_POOL_MAX_CONNECTIONS: u32 = 4;
pub const BROKER_POOL_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// `Retry-After` on a 503 (saturated: a lock wait timed out or no connection
/// was free).
const RETRY_AFTER_BUSY_SECS: u64 = 5;

/// [`refuse_nul`] as on the public API.
async fn nul_refused(req: Request, next: Next) -> Response {
    refuse_nul(crate::serve::routes::route_table(), req, next).await
}

/// The router the broker listener serves.
pub fn router(state: AppState) -> Router {
    router_with_journal(state).0
}

/// [`router`], and the handle that writes the read proxy's queued journal
/// at shutdown (`None` when the proxy is off).
pub fn router_with_journal(state: AppState) -> (Router, Option<broker_proxy::BrokerJournalDrain>) {
    let mut drain = None;
    let mut reads = Router::new()
        .route(&format!("{BROKER_PREFIX}/whoami"), get(whoami))
        // A plugin that serves `certificate` cloud identities has its CSR
        // signed for an exchange core started (ADR-0090).
        .route(
            &crate::api::plugin::step_credential::sign_route_path(),
            axum::routing::post(crate::api::plugin::step_credential::sign),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authenticate_plugin,
        ));
    // The read proxy (slice d3). Every method reaches the handler — after
    // authentication, the proxy permit and the kill switch — so a write is
    // refused with a 405 that is journaled like any other refusal, not
    // dropped by the router. The proxy is an outer layer, so authentication
    // finds it to take the permit.
    let shared_proxy = state
        .broker_plugins
        .clone()
        .or_else(|| state.plugins.clone())
        .map(|store| {
            let (proxy, journal) = broker_proxy::BrokerProxy::spawn_with_drain(
                store,
                state.clock.clone(),
                state.secrets.clone(),
                state.step_credential_exchanges.clone(),
                state.broker_journal_queue,
                broker_proxy::LoopbackUpstreams::new(
                    state.broker_upstream_loopback_allowed,
                    state.broker_upstream_loopback_ports.clone(),
                ),
                state.broker_recheck_interval,
            );
            drain = journal;
            proxy
        });
    let proxy = shared_proxy
        .clone()
        .map(|proxy| {
            // The passthrough route (ADR-0090): a step credential exchange's
            // own signed requests, whose `Authorization` is the cloud's, so the
            // plugin's token rides in its own header.
            let exchange = Router::new()
                .route(
                    &broker_proxy::exchange_route_path(),
                    any(broker_proxy::forward_exchange),
                )
                .route_layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    authenticate_plugin_for_exchange,
                ));
            // The short route reaches a slot's `default`; the named route
            // any connection the slot holds (ADR 0097 §6). One handler reads
            // both paths raw.
            Router::new()
                .route(&broker_proxy::route_path(), any(broker_proxy::proxy))
                .route(
                    &broker_proxy::slot_connection_route_path(),
                    any(broker_proxy::proxy),
                )
                .route_layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    authenticate_plugin_for_proxy,
                ))
                .merge(exchange)
                .layer(Extension(proxy))
        })
        .unwrap_or_default();
    // The gate API a plugin calls (ADR-0076 §7): the public API's own paths
    // and handlers, served here too because a plugin's network reaches only
    // this listener. Each authenticates a `scarab-api` token itself; an
    // external gate's token is not taken here.
    let gate_api = Router::new()
        .route(
            "/v1/orgs/{org}/gates",
            get(crate::api::plugin::gates::list_pending_gates),
        )
        .route(
            "/v1/runs/{id}/gates/{step}/release",
            axum::routing::post(crate::api::plugin::gates::release_on_broker),
        )
        .route(
            "/v1/runs/{id}/gates/{step}/note",
            axum::routing::post(crate::api::plugin::gates::note_on_broker),
        )
        .route_layer(axum::middleware::from_fn(nul_refused));
    // PluginApi (ADR-0086 §4): the public API's own routes and handlers for
    // a Plugin acting for one caller, each call with its installation token
    // AND a DelegatedCallerHandle ([`crate::api::plugin::api`]). Only the routes a
    // handle could name, never the gate routes above. The step-up guard runs
    // inside, as on the public API, so each route's operation is set for
    // `authenticate`. The read proxy's per-installation permits ride in as an
    // extension: a delegated call spends the same budget a proxied read does.
    let mut plugin_api = crate::serve::routes::Routes::plugin_api_router()
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            |State(st): State<AppState>, req: Request, next: Next| {
                crate::api::step_up::guard::guard(
                    crate::serve::routes::route_table(),
                    st,
                    req,
                    next,
                )
            },
        ))
        // Inside the check of the handle: a plugin that is not known is told
        // that, and a refusal is in the journal.
        .route_layer(axum::middleware::from_fn(nul_refused))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            |State(st): State<AppState>, req: Request, next: Next| {
                let table = crate::serve::routes::route_table();
                // Around the check of the handle, so that a read it refuses
                // has its line too. It has no client address: the connection
                // is the plugin's, which does not say where its caller is.
                let read = st.access_log.is_on().then(|| {
                    let matched = req.extensions().get::<MatchedPath>();
                    route_entry(table, req.method(), matched.map(|m| m.as_str()))
                        .and_then(|entry| sensitive_read(entry, &req, None))
                });
                recorded(
                    read.flatten(),
                    Box::pin(crate::api::plugin::api::authenticate_delegated_call(
                        table,
                        PluginState::from_ref(&st),
                        req,
                        next,
                    )),
                )
            },
        ));
    if let Some(proxy) = shared_proxy {
        // `whoami` reads the store, so it spends the same per-minute budget
        // (but holds no in-flight permit).
        reads = reads.layer(Extension(proxy.clone()));
        plugin_api = plugin_api.layer(Extension(proxy));
    }
    let router = Router::new()
        // Unauthenticated: the reachability probe (the isolation probe,
        // slice d2) must not need a token.
        .route(&format!("{BROKER_PREFIX}/healthz"), get(healthz))
        .merge(reads)
        .merge(proxy)
        .merge(gate_api)
        .merge(plugin_api)
        .layer(DefaultBodyLimit::max(BROKER_BODY_LIMIT_BYTES))
        .layer(axum::middleware::from_fn(
            crate::serve::router::request_id_middleware,
        ))
        // Outermost, so the response it rewrites already carries its
        // request id.
        .layer(axum::middleware::from_fn(scrub_internal_errors))
        .with_state(state);
    (router, drain)
}

/// The registry as the broker reaches it: its own pool when one is wired.
fn broker_store(st: &AppState) -> Option<&dyn PluginStore> {
    st.broker_plugins.as_deref().or(st.plugins.as_deref())
}

/// Why the broker refused a call.
enum BrokerError {
    Api(ApiError),
    /// 503: saturated — no connection free, or a lock wait timed out.
    Busy,
}

impl From<ApiError> for BrokerError {
    fn from(e: ApiError) -> Self {
        BrokerError::Api(e)
    }
}

impl From<PluginStoreError> for BrokerError {
    fn from(e: PluginStoreError) -> Self {
        match e {
            PluginStoreError::Busy(why) => {
                tracing::warn!(%why, "broker: plugin store busy");
                BrokerError::Busy
            }
            // Uninstalled since this request was authenticated: the token
            // now maps to nothing, as it will on the next request.
            PluginStoreError::NotFound => BrokerError::Api(ApiError::Unauthorized),
            e => BrokerError::Api(plugin_store_api_error(e)),
        }
    }
}

fn retry_after(status: StatusCode, secs: u64, body: String) -> Response {
    let mut resp = (status, body).into_response();
    resp.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(secs));
    resp
}

impl IntoResponse for BrokerError {
    fn into_response(self) -> Response {
        match self {
            BrokerError::Api(e) => e.into_response(),
            BrokerError::Busy => retry_after(
                StatusCode::SERVICE_UNAVAILABLE,
                RETRY_AFTER_BUSY_SECS,
                "the broker is busy; retry the request".into(),
            ),
        }
    }
}

/// `Authorization: Bearer <token>` → verified ServiceAccount → installation
/// by id → enabled → [`PluginCaller`]. Anything that does not map is a 401
/// (a reinstalled plugin's old token maps to nothing); a killed installation
/// is a 403 naming the kill switch.
async fn authenticate_plugin(State(st): State<AppState>, req: Request, next: Next) -> Response {
    authenticate(st, req, next, Gate::None).await
}

/// [`authenticate_plugin`], plus one of the installation's read-proxy
/// permits — taken after the token is verified and before
/// the installation (or anything else) is read, so a flood of proxied
/// requests is turned away without touching the store or a secret. The
/// permit rides in the request to the handler, which holds it until the
/// response stream ends.
async fn authenticate_plugin_for_proxy(
    State(st): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    authenticate(st, req, next, Gate::Proxy).await
}

/// [`authenticate_plugin_for_proxy`] for the passthrough route (ADR-0090):
/// the token is read from [`scarab_plugin::PLUGIN_BROKER_TOKEN_HEADER`],
/// since the request's `Authorization` is the cloud's.
async fn authenticate_plugin_for_exchange(
    State(st): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    authenticate(st, req, next, Gate::Exchange).await
}

/// Which per-installation permit a route takes before the first read, and
/// where its token is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    None,
    Proxy,
    /// A proxy permit, and the token in the broker token header.
    Exchange,
}

async fn authenticate(st: AppState, mut req: Request, next: Next, gate: Gate) -> Response {
    let token = match gate {
        Gate::Exchange => req
            .headers()
            .get(scarab_plugin::PLUGIN_BROKER_TOKEN_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        Gate::None | Gate::Proxy => req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::to_string),
    };
    let id = match verified_installation_id(&st, token.as_deref()).await {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    if gate != Gate::None {
        let Some(proxy) = req
            .extensions()
            .get::<Arc<broker_proxy::BrokerProxy>>()
            .cloned()
        else {
            tracing::error!("broker: the read proxy route has no proxy layer");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let method = req.method().as_str().to_string();
        let path = req.uri().path().to_string();
        match broker_proxy::take_permit(&proxy, &id, &method, &path).await {
            Ok(permit) => {
                req.extensions_mut().insert(permit);
            }
            Err(refused) => return refused,
        }
    }
    match caller(&st, &id).await {
        Ok(caller) => {
            req.extensions_mut().insert(caller);
            next.run(req).await
        }
        Err(e) => e.into_response(),
    }
}

/// The installation id `token` proves — no database read.
async fn verified_installation_id(
    st: &AppState,
    token: Option<&str>,
) -> Result<String, BrokerError> {
    let token = token
        .filter(|t| !t.is_empty())
        .ok_or(ApiError::Unauthorized)?;
    let Some(verifier) = st.plugin_tokens.as_deref() else {
        // No verifier wired: nothing can be proven, so nothing is accepted.
        tracing::warn!("broker: no plugin token verifier configured; refusing the call");
        return Err(ApiError::Unauthorized.into());
    };
    let sa = verifier.verify(token).await.map_err(|e| {
        tracing::info!(error = %e, "broker: plugin token rejected");
        ApiError::Unauthorized
    })?;
    if sa.namespace != st.plugin_policy.namespace {
        tracing::warn!(
            namespace = %sa.namespace,
            expected = %st.plugin_policy.namespace,
            "broker: token from outside the plugin namespace"
        );
        return Err(ApiError::Unauthorized.into());
    }
    let id = installation_id_of_service_account(&sa.service_account).ok_or_else(|| {
        tracing::warn!(service_account = %sa.service_account, "broker: not a plugin ServiceAccount");
        ApiError::Unauthorized
    })?;
    Ok(id.to_string())
}

async fn caller(st: &AppState, id: &str) -> Result<PluginCaller, BrokerError> {
    let store = broker_store(st).ok_or(ApiError::NotFound)?;
    // The kill switch's check: a fresh read every request, never cached.
    let installation = store
        .installation_by_id(id)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    if installation.state == InstallationState::Killed {
        return Err(ApiError::Denied(format!(
            "plugin installation `{}` is killed (ADR-0072 §10)",
            installation.name
        ))
        .into());
    }
    // The runtime scales a held Plugin to zero, but a Pod still running, or
    // inside its termination grace, must not keep using the broker (git-bug
    // da0af59). Pending and Probing pass: the runtime starts the Pod before
    // it records Running.
    if installation.held_by_the_runtime() {
        return Err(ApiError::Denied(format!(
            "plugin installation `{}` is held by the plugin runtime ({})",
            installation.name,
            installation.runtime_status.as_str()
        ))
        .into());
    }
    Ok(PluginCaller(installation))
}

/// Every 500 the broker would send becomes `internal error; request id <id>`
/// — the detail (a database error's text, say) is logged under that id for
/// an operator, never handed to an untrusted plugin (red-team F-5).
///
/// A proxied upstream's own 500 is not one of ours: its body is the
/// vendor's, and it passes through untouched.
async fn scrub_internal_errors(req: Request, next: Next) -> Response {
    let resp = next.run(req).await;
    if resp.status() != StatusCode::INTERNAL_SERVER_ERROR
        || resp
            .extensions()
            .get::<broker_proxy::UpstreamResponse>()
            .is_some()
    {
        return resp;
    }
    let request_id = resp
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_string();
    let (mut parts, body) = resp.into_parts();
    let detail = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) => format!("<unreadable error body: {e}>"),
    };
    tracing::error!(
        request_id = %request_id,
        error = %detail,
        "broker: internal error (the plugin is told only the request id)"
    );
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    Response::from_parts(
        parts,
        Body::from(format!("internal error; request id {request_id}")),
    )
}

async fn healthz() -> &'static str {
    "ok"
}

/// One connection of a slot, as whoami lists it: its name, and whether an
/// org admin has it suspended (ADR 0097 §7). Never its URL, its credential
/// or who suspended it.
#[derive(Debug, Serialize)]
struct WhoAmIConnection {
    name: String,
    suspended: bool,
}

#[derive(Debug, Serialize)]
struct WhoAmI {
    installation_id: String,
    org: String,
    name: String,
    plugin: String,
    /// `plugin:<name>`.
    principal: String,
    capabilities: Vec<PluginCapability>,
    /// Each declared connection slot's connections by name, sorted, each
    /// with whether it is suspended (ADR 0097 §7, §8); a slot with nothing
    /// bound lists none. Never a URL or a credential.
    connections: std::collections::BTreeMap<String, Vec<WhoAmIConnection>>,
}

/// Who the broker thinks the caller is — what a plugin checks at start —
/// and the connections each of its slots holds, suspended or not, so a
/// plugin re-reading it on its standby check stops calling a suspended one. It reads the store, so it
/// spends one request of the installation's per-minute broker budget (429
/// once that is spent) — but holds no in-flight permit, so a plugin whose
/// streams hold all of them (a restart racing their teardown) still passes
/// its start check. A store that cannot answer is a 503, as for the
/// broker's other reads.
async fn whoami(
    State(st): State<AppState>,
    Extension(PluginCaller(i)): Extension<PluginCaller>,
    proxy: Option<Extension<Arc<broker_proxy::BrokerProxy>>>,
) -> Result<Json<WhoAmI>, BrokerError> {
    if let Some(Extension(proxy)) = proxy {
        if !proxy.try_spend_rate(&i.id) {
            return Err(ApiError::TooManyRequests(
                "this plugin installation has made as many broker requests in the last minute \
                 as it may"
                    .into(),
            )
            .into());
        }
    }
    let store = broker_store(&st).ok_or(BrokerError::Busy)?;
    let bound = store.connections(&i.id).await.map_err(|e| {
        tracing::warn!(error = %e, "broker: whoami could not read the connections");
        BrokerError::Busy
    })?;
    let mut connections: std::collections::BTreeMap<String, Vec<WhoAmIConnection>> = i
        .manifest
        .connections
        .iter()
        .map(|s| (s.name.clone(), Vec::new()))
        .collect();
    for c in bound {
        // A binding on a slot the manifest no longer declares is not the
        // plugin's to use: not listed.
        if let Some(names) = connections.get_mut(&c.slot) {
            names.push(WhoAmIConnection {
                suspended: c.suspended.is_some(),
                name: c.name,
            });
        }
    }
    for names in connections.values_mut() {
        names.sort_by(|a, b| a.name.cmp(&b.name));
    }
    Ok(Json(WhoAmI {
        principal: i.principal().subject().to_string(),
        installation_id: i.id,
        org: i.org,
        name: i.name,
        plugin: i.plugin,
        capabilities: i.manifest.capabilities,
        connections,
    }))
}

/// Static `(installation id, token)` pairs standing in for TokenReview —
/// `SCARAB_DEV_PLUGIN_TOKENS`, accepted at boot only under
/// `SCARAB_DEV_INSECURE` and announced loudly. A matching token verifies as
/// the installation's ServiceAccount in the plugin namespace, so everything
/// after verification runs exactly as in production.
pub struct DevPluginTokens {
    namespace: String,
    tokens: Vec<(String, String)>,
}

impl DevPluginTokens {
    pub fn new(namespace: impl Into<String>, tokens: Vec<(String, String)>) -> Self {
        Self {
            namespace: namespace.into(),
            tokens,
        }
    }
}

#[async_trait::async_trait]
impl PluginTokenVerifier for DevPluginTokens {
    async fn verify(&self, token: &str) -> Result<VerifiedServiceAccount, TokenRejected> {
        // Compare digests, so the comparison's time does not depend on how
        // much of a token matched.
        let presented = Sha256::digest(token.as_bytes());
        self.tokens
            .iter()
            .find(|(_, t)| Sha256::digest(t.as_bytes()) == presented)
            .map(|(id, _)| VerifiedServiceAccount {
                namespace: self.namespace.clone(),
                service_account: scarab_plugin::service_account_for(id),
            })
            .ok_or_else(|| TokenRejected("not a configured dev plugin token".into()))
    }
}
