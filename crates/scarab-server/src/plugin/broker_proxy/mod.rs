//! The CredentialBroker's read proxy (ADR-0072 §5, MMP slice d3):
//! `GET|HEAD /_scarab/plugin/v1/slots/{slot}/connections/{connection}/{*path}`
//! (ADR 0097 §6), and `GET|HEAD /_scarab/plugin/v1/connections/{slot}/{*path}`,
//! the short form that reaches the slot's connection `default` and no other.
//! A name the slot does not hold is a 404, never another connection; every
//! forwarded response says which connection answered in
//! [`CONNECTION_HEADER`].
//!
//! For each request a Plugin sends, the broker
//!
//! 1. takes one of the connection's [`PROXY_CONCURRENCY_PER_CONNECTION`]
//!    permits — in authentication, before any store or secret read, so a
//!    flood is turned away (429) without touching either. A connection gets
//!    its permits once the store has returned its row; until then a
//!    request to it pays from its installation's budget, so names nobody
//!    bound share that one budget (ADR 0097 §7);
//! 2. checks it against the manifest's **read rules**
//!    ([`scarab_plugin::match_read_request`]: decoded before matching, `*` =
//!    one segment, traversal and encoded separators refused, and only the
//!    query keys the matched rule lists, each once);
//! 3. reserves a slot in the journal queue — full, it refuses (503): it
//!    never forwards what it cannot journal;
//! 4. adds the credential — `Authorization: Bearer <secret>` — to an
//!    **allowlist** of the Plugin's headers ([`REQUEST_HEADERS`]); the
//!    Plugin's own `Authorization` (its ServiceAccount token) is not on it,
//!    so it never leaves the cluster;
//! 5. forwards the matched path and query, re-encoded canonically, to the
//!    PluginConnection's admin-bound `base_url`; and
//! 6. journals it, off the request path: a `head` row through the reserved
//!    slot when the response head arrives, an `end` row when the body ends.
//!
//! **The destination is always the admin-bound `base_url`.** The upstream
//! URL is built from the binding and the matched, re-encoded path and query
//! only — never from the request's authority, its `Host` header or anything
//! else a Plugin sends — so a Plugin cannot aim the credential at a host of
//! its choosing. That is the core property of brokered mode (ADR-0072 §6).
//!
//! A step credential exchange's binding may hold the manifest's host
//! template instead of one host: the identity's setting fills one label in,
//! never the Plugin ([`forward_exchange`]).
//!
//! The rest follows from the Plugin being an untrusted caller:
//!
//! - **headers are allowlisted both ways**: a Plugin cannot steer the
//!   upstream's method, path or identity with a header the upstream honours
//!   (`X-HTTP-Method-Override`, `X-Original-URL`, grpc-gateway's
//!   `Grpc-Metadata-Token`, Kubernetes' `Impersonate-User`), and gets back
//!   only [`RESPONSE_HEADERS`] — never a session or anything carrying the
//!   credential;
//! - **response bodies are read for the credential**: a body that holds it
//!   is cut before the chunk that completes it, however the chunks split
//!   it, and no `Accept-Encoding` goes upstream so a body is never
//!   compressed past reading (a compressed one is refused);
//! - **destinations are pinned**: the bound host is resolved once per
//!   connection and only an address that is not link-local or loopback is
//!   connected to;
//! - **no request body** (a read carries none) and **no redirects** — a 3xx
//!   is handed back, never followed, so an upstream cannot bounce the
//!   credential elsewhere;
//! - a custom CA is the **only** trust anchor for its connection, and there
//!   is no skip-verify;
//! - a **suspended** connection's calls are refused (403, journaled
//!   `suspended`), read from its row on every request (ADR 0097 §7);
//! - responses **stream**, and every stream re-checks the kill switch (and
//!   its binding) every [`KILL_RECHECK_INTERVAL`]: a kill, an uninstall, a
//!   re-bind, an unbind or a suspend cuts a stream already open within that
//!   interval,
//!   not when it happens to end — and a cut stream always ends in an error,
//!   never a clean end the Plugin could take for the whole response.

mod destination;
mod exchange;
mod journal;
mod limits;
mod stream;
mod upstream;

pub(crate) use destination::resolve_exchange_destination;
pub(crate) use exchange::{exchange_route_path, forward_exchange, split_exchange_path};
pub use journal::BrokerJournalDrain;
pub(crate) use upstream::{upstream_client, LoopbackUpstreams};

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
// Tokio's clock, so a test can pause and advance it past a cache's limits.
use tokio::time::Instant;

use scarab_plugin::{
    match_read_request, validate_connection_name, BrokerJournalEntry, ConnectionSlot,
    InstallationState, PluginCapability, PluginConnection, PluginStore, ReadRequestMatch,
    ReadRequestRefusal, DEFAULT_CONNECTION,
};

use crate::base::metrics::record_plugin_journal_lost;
use crate::plugin::caller::{PluginCaller, BROKER_PREFIX};
use crate::plugin::store::{plugin_connection_secret_scope, PLUGIN_CONNECTION_CREDENTIALS_ORG};
use scarab_engine::Clock;
use scarab_secrets::SecretProvider;

use crate::plugin::broker_proxy::journal::{write_journal, Draft};
use crate::plugin::broker_proxy::limits::{BrokerPermits, ConnectionKey, Door, IdleCache, Limit};
use crate::plugin::broker_proxy::stream::{body_stream, response_is_encoded, Pump};
use crate::plugin::broker_proxy::upstream::{
    denied_destination, denied_destination_refusal, forwardable_request_headers,
    forwardable_response_headers, has_body, split_broker_path, upstream_client_with, upstream_url,
    BrokerTarget, UpstreamHttp,
};

/// How often an open response stream re-reads the kill switch and its
/// binding. A kill reaches an open stream within this long.
pub const KILL_RECHECK_INTERVAL: Duration = Duration::from_secs(5);

/// How long one re-check may take. A re-check that times out or fails to
/// read counts as unreadable; [`KILL_RECHECK_UNREADABLE_TO_CUT`] in a row
/// cut the stream. A read that *says* killed or re-bound cuts at once.
pub const KILL_RECHECK_TIMEOUT: Duration = Duration::from_secs(2);

pub const KILL_RECHECK_UNREADABLE_TO_CUT: u32 = 2;

/// Proxied requests one connection may have in flight in this process
/// (ADR 0097 §7). A reporter needs one long watch stream plus a few short
/// reads per connection.
pub const PROXY_CONCURRENCY_PER_CONNECTION: usize = 16;

/// Proxied requests one connection may start per minute in this process,
/// refilled evenly (a token bucket of this size). A reporter's steady
/// traffic is a few reads a second.
pub const PROXY_REQUESTS_PER_MINUTE_PER_CONNECTION: u32 = 600;

/// PluginApi calls one installation may have in flight in this process.
pub const PROXY_CONCURRENCY_PER_INSTALLATION: usize = 16;

/// Requests one installation may start per minute in this process that are
/// not paid from a connection's own budget: whoami, PluginApi calls, and a
/// proxied request to a connection with no permits here yet (one the store
/// has not returned in the last minute, or a name nobody bound).
pub const PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION: u32 = 600;

/// Proxied requests every installation together may have in flight in this
/// process.
pub const PROXY_CONCURRENCY_TOTAL: usize = 256;

/// The journal queue between requests and the writer (the default of
/// `AppState::broker_journal_queue`).
pub const JOURNAL_QUEUE: usize = 4096;

/// Upstream connect timeout, and how long the upstream has to send its
/// response head. There is no total timeout: a watch stream is meant to stay
/// open, and the kill re-check is what bounds it.
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const UPSTREAM_HEADERS_TIMEOUT: Duration = Duration::from_secs(30);

/// How many entries the writer folds into one INSERT.
const JOURNAL_BATCH: usize = 256;

/// How much of a request's path, query and slot the journal keeps.
const MAX_JOURNAL_PATH_CHARS: usize = 2048;

const MAX_JOURNAL_QUERY_CHARS: usize = 2048;

const MAX_JOURNAL_SLOT_CHARS: usize = 63;

const RETRY_AFTER_TOO_MANY_SECS: u64 = 1;

const RETRY_AFTER_BUSY_SECS: u64 = 5;

/// Why a stream is cut when the upstream's body holds the credential.
const CREDENTIAL_IN_BODY: &str = "cut: the upstream response held the credential";

/// Response chunks buffered between the upstream and the Plugin.
const STREAM_BUFFER_CHUNKS: usize = 16;

/// An upstream client unused this long is dropped; the next request for its
/// CA builds a new one.
const CLIENT_IDLE: Duration = Duration::from_secs(10 * 60);

/// A bound credential is read from the secret store again once its cached
/// value is this old, used or not. A re-bind or an unbind drops the cached
/// value at once; this limit covers a secret rotated or deleted in the
/// store itself, which the broker is not told about. A secret gone from the
/// store is refused (`credential missing`) from the next read on, never
/// served from the old value.
pub const CREDENTIAL_MAX_AGE: Duration = Duration::from_secs(60);

/// The Plugin's headers that may travel upstream — content negotiation,
/// conditional reads and an identifying agent, nothing that could change
/// what the upstream does or as whom. (No `Range` or `Cache-Control`: the
/// Argo CD reporter needs neither. No `Accept-Encoding`, deliberately: the
/// broker reads every response body for the credential, and cannot read a
/// compressed one.)
pub const REQUEST_HEADERS: [&str; 5] = [
    "accept",
    "accept-language",
    "if-none-match",
    "if-modified-since",
    "user-agent",
];

/// The upstream's headers that may travel back: what describes the body and
/// its caching, and `retry-after`. Not `set-cookie` or any other session, not
/// `location` or `www-authenticate` (they can name the bound URL and realm).
pub const RESPONSE_HEADERS: [&str; 10] = [
    "content-type",
    "content-length",
    "content-encoding",
    "etag",
    "last-modified",
    "cache-control",
    "date",
    "vary",
    "retry-after",
    "expires",
];

/// The response header that names the connection a forwarded response came
/// through (ADR 0097 §4, §6), so a plugin can key its caches on it. Set by
/// the broker from the stored binding after the [`RESPONSE_HEADERS`]
/// allowlist, which drops an upstream's own: an upstream cannot forge it.
///
/// Its presence says whose answer it is: present, the upstream's, whatever
/// the status; absent, the broker's own refusal or error. An exchange rule
/// cannot declare it as a response header
/// ([`scarab_plugin::ExchangeRequestRule::response_headers`]).
pub const CONNECTION_HEADER: &str = "x-scarab-connection";

/// The short route's path, as `broker::router` registers it: the slot's
/// connection `default`.
pub fn route_path() -> String {
    format!("{BROKER_PREFIX}/connections/{{slot}}/{{*path}}")
}

/// The named route's path, as `broker::router` registers it (ADR 0097 §6).
pub fn slot_connection_route_path() -> String {
    format!("{BROKER_PREFIX}/slots/{{slot}}/connections/{{connection}}/{{*path}}")
}

/// Marks a response as the upstream's own: the broker's 500-scrubber
/// (`broker::scrub_internal_errors`) passes it through, since its body is the
/// vendor's, not an internal error of Scarab's.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UpstreamResponse;

/// One of the broker's [`PROXY_CONCURRENCY_TOTAL`] permits, and one of the
/// connection's (or, for PluginApi, the installation's) when the door gave
/// one; taken in authentication and held until the response stream ends.
/// A proxied request whose connection has no permits yet holds one of its
/// installation's instead, until it takes its connection's once the store
/// has returned the row ([`BrokerProxy::admit`]).
#[derive(Clone)]
pub(crate) struct ProxyPermit(Arc<PermitParts>);

struct PermitParts {
    /// Held, never read: dropping it frees the broker-wide permit.
    _total: OwnedSemaphorePermit,
    own: Option<OwnedSemaphorePermit>,
    /// The installation's permit of an unconfirmed door, let go at admit.
    unconfirmed: Mutex<Option<OwnedSemaphorePermit>>,
}

impl ProxyPermit {
    fn new(
        total: OwnedSemaphorePermit,
        own: Option<OwnedSemaphorePermit>,
        unconfirmed: Option<OwnedSemaphorePermit>,
    ) -> Self {
        Self(Arc::new(PermitParts {
            _total: total,
            own,
            unconfirmed: Mutex::new(unconfirmed),
        }))
    }

    /// Whether it holds the connection's permit already.
    fn holds_own(&self) -> bool {
        self.0.own.is_some()
    }

    /// Let the installation's permit of an unconfirmed door go: the request
    /// now holds its connection's.
    fn release_unconfirmed(&self) {
        self.0
            .unconfirmed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }
}

/// What the proxy route shares across requests: the registry on the
/// broker's pool, the journal queue, the per-connection and
/// per-installation permits and the upstream clients (one per distinct CA
/// and [`UpstreamHttp`]).
pub struct BrokerProxy {
    store: Arc<dyn PluginStore>,
    journal: Option<mpsc::Sender<BrokerJournalEntry>>,
    /// Refusals not journaled because the queue was over half full.
    refusals_unjournaled: AtomicU64,
    permits: Mutex<BrokerPermits>,
    /// The broker-wide in-flight limit.
    total: Arc<Semaphore>,
    clients: Mutex<IdleCache<reqwest::Client>>,
    /// Bound credentials by `credential_ref`, so a request does not read
    /// the secret store each time; each is read again once it is
    /// [`CREDENTIAL_MAX_AGE`] old.
    credentials: Mutex<IdleCache<Arc<Vec<u8>>>>,
    /// Which upstream connections may go to loopback (tests only).
    loopback: LoopbackUpstreams,
    /// How often an open stream re-checks the kill switch and its binding
    /// ([`KILL_RECHECK_INTERVAL`] but in tests).
    recheck_interval: Duration,
    /// The clock the journal and the kill-switch recheck read.
    clock: Arc<dyn Clock>,
    /// Where bound connections' credentials are read. `None`: every
    /// proxied request is refused (500, "no secret store").
    secrets: Option<Arc<dyn SecretProvider>>,
    /// Open step credential exchanges, which the passthrough route checks
    /// (ADR-0090). `None`: every exchange request is refused.
    exchanges: Option<Arc<dyn scarab_cloud_identity::StepCredentialExchangeStore>>,
}

impl BrokerProxy {
    /// A proxy over `store`, with a `journal_queue`-entry journal queue and
    /// its writer spawned on the current Tokio runtime, and the handle that
    /// writes the queued journal at shutdown. Without a runtime there is no
    /// writer (and no handle), and the proxy refuses every request (503): it
    /// never forwards what it cannot journal. `loopback` lets
    /// upstream connections go to loopback, for a test's fake upstream;
    /// `recheck_interval` is how often an open stream re-checks.
    pub(crate) fn spawn_with_drain(
        store: Arc<dyn PluginStore>,
        clock: Arc<dyn Clock>,
        secrets: Option<Arc<dyn SecretProvider>>,
        exchanges: Option<Arc<dyn scarab_cloud_identity::StepCredentialExchangeStore>>,
        journal_queue: usize,
        loopback: LoopbackUpstreams,
        recheck_interval: Duration,
    ) -> (Arc<Self>, Option<BrokerJournalDrain>) {
        let mut drain = None;
        let journal = tokio::runtime::Handle::try_current().ok().map(|rt| {
            let (tx, rx) = mpsc::channel(journal_queue.max(2));
            let (stop, stopped) = oneshot::channel();
            let writer = rt.spawn(write_journal(store.clone(), rx, stopped));
            drain = Some(BrokerJournalDrain { stop, writer });
            tx
        });
        if journal.is_none() {
            tracing::error!(
                "broker: no Tokio runtime for the journal writer; the read proxy is off"
            );
        }
        let proxy = Arc::new(Self {
            store,
            journal,
            refusals_unjournaled: AtomicU64::new(0),
            permits: Mutex::new(BrokerPermits::default()),
            total: Arc::new(Semaphore::new(PROXY_CONCURRENCY_TOTAL)),
            clients: Mutex::new(IdleCache::new(CLIENT_IDLE)),
            credentials: Mutex::new(IdleCache::aged(CREDENTIAL_MAX_AGE)),
            loopback,
            recheck_interval,
            clock,
            secrets,
            exchanges,
        });
        (proxy, drain)
    }

    /// Now, by the proxy's clock: what its journal rows are stamped with.
    async fn now_ms(&self) -> i64 {
        self.clock.now().await.0
    }

    fn permits(&self) -> std::sync::MutexGuard<'_, BrokerPermits> {
        self.permits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The broker-wide permit first, so a request the broker is too busy
    /// for spends none of its connection's or installation's budget; then
    /// the door of the connection `key` names ([`BrokerPermits::at_the_door`]).
    fn door_permit(&self, key: &ConnectionKey) -> Result<ProxyPermit, Limit> {
        let total = self
            .total
            .clone()
            .try_acquire_owned()
            .map_err(|_| Limit::Total)?;
        Ok(match self.permits().at_the_door(key, Instant::now())? {
            Door::Connection(permit) => ProxyPermit::new(total, Some(permit), None),
            Door::Unconfirmed(installation) => ProxyPermit::new(total, None, Some(installation)),
        })
    }

    /// The connection's in-flight permit for a request whose door gave
    /// none ([`Door::Unconfirmed`]), now that the store has returned the
    /// connection's row; `None` when the door gave one already. Once taken,
    /// the installation's permit the door held is let go, so a long stream
    /// holds only its connection's; refused, it goes with the request.
    fn admit(
        &self,
        permit: &ProxyPermit,
        installation_id: &str,
        connection: &PluginConnection,
    ) -> Result<Option<OwnedSemaphorePermit>, Refusal> {
        if permit.holds_own() {
            return Ok(None);
        }
        let key = ConnectionKey::new(installation_id, &connection.slot, &connection.name);
        let own = self
            .permits()
            .admit(&key, Instant::now())
            .map_err(limit_refusal)?;
        permit.release_unconfirmed();
        Ok(Some(own))
    }

    /// One of `installation_id`'s permits and one of the broker's, for a
    /// PluginApi call (ADR-0086 §4), from the installation's budget, not a
    /// connection's. `None` when the installation or the broker is at its
    /// limit; nothing is journaled here (the delegated-call journal records
    /// the refusal).
    pub(crate) fn try_plugin_api_permit(&self, installation_id: &str) -> Option<ProxyPermit> {
        let total = self.total.clone().try_acquire_owned().ok()?;
        let own = self
            .permits()
            .try_take_installation(installation_id, Instant::now())
            .ok()?;
        Some(ProxyPermit::new(total, Some(own), None))
    }

    /// Spend one request of `installation_id`'s per-minute budget, holding
    /// no in-flight permit: for the broker's `whoami`, a short store read
    /// that must answer while the plugin's streams hold every permit.
    /// `false` once the minute's budget is spent.
    pub(crate) fn try_spend_rate(&self, installation_id: &str) -> bool {
        self.permits()
            .try_spend_installation(installation_id, Instant::now())
            .is_ok()
    }

    fn cached_credential(&self, credential_ref: &str) -> Option<Arc<Vec<u8>>> {
        self.credentials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(credential_ref, Instant::now())
    }

    fn cache_credential(&self, credential_ref: &str, value: Arc<Vec<u8>>) {
        self.credentials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(credential_ref.to_string(), value, Instant::now());
    }

    /// Drop a credential whose binding is gone (re-bound or unbound).
    fn forget_credential(&self, credential_ref: &str) {
        self.credentials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(credential_ref);
    }

    /// A slot in the journal queue, held until the request's row is sent
    /// through it — so that row cannot be dropped. `None` = full: the request is
    /// refused without a row, which is counted here.
    fn reserve_journal(&self) -> Option<mpsc::OwnedPermit<BrokerJournalEntry>> {
        let slot = self.journal.clone()?.try_reserve_owned().ok();
        if slot.is_none() {
            record_plugin_journal_lost(1);
        }
        slot
    }

    /// Journal a refusal — while the queue is under half full. Past that,
    /// refusals are counted and logged instead, so a flood of them can never
    /// take the room a forwarded request needs to be journaled.
    fn journal_refusal(&self, entry: BrokerJournalEntry) {
        let Some(tx) = &self.journal else {
            return;
        };
        if tx.capacity() > tx.max_capacity() / 2 && tx.try_send(entry).is_ok() {
            return;
        }
        record_plugin_journal_lost(1);
        let unjournaled = self.refusals_unjournaled.fetch_add(1, Ordering::Relaxed) + 1;
        // Logged at 1, 2, 4, 8, …: a flood is visible without flooding the log.
        if unjournaled.is_power_of_two() {
            tracing::warn!(
                unjournaled,
                "broker: journal queue over half full; refusals are counted, not journaled"
            );
        }
    }

    /// Journal a stream's `end` row; never waits. Its `head` row went
    /// through a reserved slot, so a full queue costs only the byte count
    /// and how it ended.
    fn journal_end(&self, entry: BrokerJournalEntry) {
        let Some(tx) = &self.journal else {
            return;
        };
        let Err(unsent) = tx.try_send(entry) else {
            return;
        };
        record_plugin_journal_lost(1);
        match unsent {
            mpsc::error::TrySendError::Closed(_) => tracing::info!(
                "broker: the journal was closed for shutdown; an open stream's end row was not \
                 written"
            ),
            mpsc::error::TrySendError::Full(_) => {
                tracing::error!("broker: journal queue full; an end row was dropped")
            }
        }
    }

    /// The upstream client for a connection's CA that speaks `http` (one per
    /// distinct pair).
    fn client(&self, ca_pem: Option<&str>, http: UpstreamHttp) -> Result<reqwest::Client, String> {
        let ca = ca_pem.map_or_else(
            || "-".to_string(),
            |pem| {
                Sha256::digest(pem.as_bytes())
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect()
            },
        );
        let key = format!("{http:?}/{ca}");
        let now = Instant::now();
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(client) = clients.get(&key, now) {
            return Ok(client);
        }
        let client = upstream_client_with(ca_pem, self.loopback.clone(), http)?;
        clients.insert(key, client.clone(), now);
        Ok(client)
    }

    /// Refuse `url`, the destination bound in `slot`, when its host is an IP
    /// address the broker does not connect to. An address never reaches the
    /// client's resolver, which checks what a host name resolves to.
    fn check_ip_destination(
        &self,
        installation_id: &str,
        slot: &str,
        url: &reqwest::Url,
    ) -> Result<(), Refusal> {
        let ip = url.host_str().and_then(|h| {
            h.trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
                .ok()
        });
        match ip.filter(|ip| !self.loopback.admits(*ip)) {
            None => Ok(()),
            Some(ip) => {
                tracing::warn!(installation = %installation_id, slot, %ip,
                    "broker: the bound destination is an address the broker does not connect to");
                Err(denied_destination_refusal(slot))
            }
        }
    }

    /// Is the stream still allowed to run: the installation enabled, and
    /// the connection `(slot, connection)` still bound to the credential it
    /// started with, and not suspended?
    async fn still_authorised(
        &self,
        installation_id: &str,
        slot: &str,
        connection: &str,
        credential_ref: &str,
    ) -> Result<(), Recheck> {
        match self.store.installation_by_id(installation_id).await {
            Ok(Some(i)) if i.held_by_the_runtime() => {
                return Err(Recheck::Decided(
                    "cut: the plugin runtime held the installation",
                ))
            }
            Ok(Some(i)) if i.state == InstallationState::Enabled => {}
            Ok(_) => {
                return Err(Recheck::Decided(
                    "cut: the installation was killed or uninstalled",
                ))
            }
            // Read, and not one this server can act on.
            Err(e) if e.unreadable().is_some() => {
                return Err(Recheck::Decided(
                    "cut: this server cannot read the installation",
                ))
            }
            Err(_) => {
                return Err(Recheck::Unreadable(
                    "cut: the kill switch could not be read",
                ))
            }
        }
        match self
            .store
            .connection(installation_id, slot, connection)
            .await
        {
            // Suspended: its binding stays, and so does the cached credential.
            Ok(Some(c)) if c.credential_ref == credential_ref && c.suspended.is_some() => {
                Err(Recheck::Decided("cut: the connection was suspended"))
            }
            Ok(Some(c)) if c.credential_ref == credential_ref => Ok(()),
            Ok(_) => {
                self.forget_credential(credential_ref);
                Err(Recheck::Decided(
                    "cut: the connection was re-bound or unbound",
                ))
            }
            Err(e) if e.unreadable().is_some() => Err(Recheck::Decided(
                "cut: this server cannot read the connection",
            )),
            Err(_) => Err(Recheck::Unreadable("cut: the connection could not be read")),
        }
    }
}

/// Why a stream's re-check did not pass.
enum Recheck {
    /// The store says stop: killed, uninstalled, re-bound, unbound or
    /// suspended.
    Decided(&'static str),
    /// The store could not say. Not proof the stream may go on, nor that it
    /// must stop: [`KILL_RECHECK_UNREADABLE_TO_CUT`] in a row cut it.
    Unreadable(&'static str),
}

/// Take the door permit of the connection the path names, before anything
/// reads the store or a secret (`broker::authenticate`): the connection's
/// own when it has permits here, else one request of the installation's
/// budget ([`BrokerPermits::at_the_door`]). Over a limit the request
/// (`method uri_path`) is refused with a 429, over the broker-wide limit
/// with a 503 — journaled like any refusal.
pub(crate) async fn take_permit(
    proxy: &BrokerProxy,
    installation_id: &str,
    method: &str,
    uri_path: &str,
) -> Result<ProxyPermit, Response> {
    // The slot and connection the path names, as sent (raw segments); both
    // empty when it names none, which no connection's permits are keyed
    // by, and so the row never reads as `default`.
    let (slot, connection, path) = match split_broker_path(uri_path) {
        Some(t) => (t.slot, t.connection, t.path),
        None => match split_exchange_path(uri_path) {
            Some((slot, path)) => (slot, DEFAULT_CONNECTION, path),
            None => ("", "", String::new()),
        },
    };
    let limit = match proxy.door_permit(&ConnectionKey::new(installation_id, slot, connection)) {
        Ok(permit) => return Ok(permit),
        Err(limit) => limit,
    };
    let started = Instant::now();
    let draft = Draft::new(
        installation_id,
        slot,
        connection,
        method,
        &path,
        proxy.now_ms().await,
        started,
    );
    let refusal = limit_refusal(limit);
    proxy.journal_refusal(draft.refused(refusal.status, refusal.reason));
    Err(refusal.respond())
}

/// The refusal for a limit: 429 for a connection's or an installation's,
/// 503 for the broker's.
fn limit_refusal(limit: Limit) -> Refusal {
    let too_many = |reason: &'static str, message: String| {
        Refusal::new(StatusCode::TOO_MANY_REQUESTS, reason, message)
            .retry_after(RETRY_AFTER_TOO_MANY_SECS)
    };
    match limit {
        Limit::Concurrency => too_many(
            "concurrency",
            format!(
                "at most {PROXY_CONCURRENCY_PER_CONNECTION} broker requests per connection at \
                 once"
            ),
        ),
        Limit::Rate => too_many(
            "rate",
            format!(
                "at most {PROXY_REQUESTS_PER_MINUTE_PER_CONNECTION} broker requests per \
                 connection per minute"
            ),
        ),
        Limit::InstallationConcurrency => too_many(
            "concurrency",
            format!(
                "at most {PROXY_CONCURRENCY_PER_INSTALLATION} broker requests per installation \
                 at once"
            ),
        ),
        Limit::InstallationRate => too_many(
            "rate",
            format!(
                "at most {PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION} broker requests per \
                 installation per minute"
            ),
        ),
        Limit::Total => Refusal::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "broker busy",
            "the broker is busy; retry",
        )
        .retry_after(RETRY_AFTER_BUSY_SECS),
    }
}

/// Why the broker refused a request: journaled (as `reason`), then answered.
struct Refusal {
    status: StatusCode,
    reason: &'static str,
    message: String,
    retry_after: Option<u64>,
}

impl Refusal {
    fn new(status: StatusCode, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            message: message.into(),
            retry_after: None,
        }
    }

    fn retry_after(mut self, secs: u64) -> Self {
        self.retry_after = Some(secs);
        self
    }

    fn respond(self) -> Response {
        let mut resp = (self.status, self.message).into_response();
        if let Some(secs) = self.retry_after {
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(secs));
        }
        resp
    }
}

/// `GET|HEAD /_scarab/plugin/v1/slots/{slot}/connections/{connection}/{*path}`
/// and its short form `…/connections/{slot}/{*path}` (`default`) —
/// authenticated, kill-switch-checked and past its connection's door
/// (`broker::authenticate`) before it runs. Both routes come here;
/// the path is read raw ([`split_broker_path`]), never through `Path`.
pub(crate) async fn proxy(
    Extension(proxy): Extension<Arc<BrokerProxy>>,
    Extension(PluginCaller(installation)): Extension<PluginCaller>,
    Extension(permit): Extension<ProxyPermit>,
    req: Request,
) -> Response {
    let started = Instant::now();
    let started_at = proxy.now_ms().await;
    let Some(BrokerTarget {
        slot: slot_raw,
        connection: connection_raw,
        named,
        path: raw_path,
    }) = split_broker_path(req.uri().path())
    else {
        return (StatusCode::NOT_FOUND, "no such broker route").into_response();
    };
    // Owned: the request is dropped before the upstream is called.
    let connection_raw = connection_raw.to_owned();
    let mut draft = Draft::new(
        &installation.id,
        slot_raw,
        &connection_raw,
        req.method().as_str(),
        &raw_path,
        started_at,
        started,
    );
    // Until a journal slot is reserved, a refusal is journaled while the
    // queue is under half full, and counted past that.
    let refuse = |draft: &Draft, refusal: Refusal| {
        proxy.journal_refusal(draft.refused(refusal.status, refusal.reason));
        refusal.respond()
    };

    if !installation.manifest.has(PluginCapability::UseConnection) {
        return refuse(
            &draft,
            Refusal::new(
                StatusCode::FORBIDDEN,
                "capability",
                format!(
                    "plugin installation `{}` was not approved for use_connection",
                    installation.name
                ),
            ),
        );
    }
    let Some(slot) = installation
        .manifest
        .connections
        .iter()
        .find(|s| s.name == slot_raw)
    else {
        let message = format!(
            "plugin installation `{}` declares no connection slot `{}`",
            installation.name, draft.slot
        );
        return refuse(
            &draft,
            Refusal::new(StatusCode::NOT_FOUND, "unknown slot", message),
        );
    };
    // A name that cannot be one (compared raw: `%71a` is not `qa`), or one
    // other than `default` in a slot that holds only `default`, is refused
    // before any store read. The store holds no such row either.
    if named
        && (validate_connection_name(&connection_raw).is_err()
            || (connection_raw != DEFAULT_CONNECTION && !slot.multiple))
    {
        return refuse(&draft, unknown_connection(slot, &draft.connection));
    }
    if has_body(req.headers()) {
        return refuse(
            &draft,
            Refusal::new(
                StatusCode::BAD_REQUEST,
                "request body",
                "a read carries no request body; the broker forwards none (ADR-0072 §5)",
            ),
        );
    }
    let matched =
        match match_read_request(slot, req.method().as_str(), &raw_path, req.uri().query()) {
            Ok(m) => m,
            Err(refusal @ ReadRequestRefusal::MethodNotAllowed(_)) => {
                let mut resp = refuse(
                    &draft,
                    Refusal::new(
                        StatusCode::METHOD_NOT_ALLOWED,
                        "method",
                        format!("{refusal}; write rules are not available (ADR-0072 MMP)"),
                    ),
                );
                resp.headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
                return resp;
            }
            Err(refusal @ ReadRequestRefusal::QueryRefused(_)) => {
                // The query as sent: what was refused is the audit's business.
                draft.note_query(req.uri().query());
                return refuse(
                    &draft,
                    Refusal::new(StatusCode::FORBIDDEN, "query", refusal.to_string()),
                );
            }
            Err(refusal) => {
                return refuse(
                    &draft,
                    Refusal::new(StatusCode::FORBIDDEN, "no read rule", refusal.to_string()),
                )
            }
        };
    draft.note_match(&matched);

    // Never forward what cannot be journaled: from here on, every outcome
    // is journaled through this slot.
    let Some(journal_slot) = proxy.reserve_journal() else {
        tracing::error!(installation = %installation.id, slot = %slot.name,
            "broker: journal queue full; refusing a read it could not journal");
        return Refusal::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "journal full",
            "the broker is busy; retry",
        )
        .retry_after(RETRY_AFTER_BUSY_SECS)
        .respond();
    };
    let headers = forwardable_request_headers(req.headers());
    let method = req.method().clone();
    // The request body (none, checked above) is dropped here, never read.
    drop(req);

    let wanted = Wanted {
        slot,
        connection: &connection_raw,
        named,
    };
    let Sent {
        connection,
        credential,
        response: upstream,
        admitted,
    } = match send_upstream(
        &proxy,
        &installation.id,
        (&wanted, &permit),
        &matched,
        method,
        headers,
    )
    .await
    {
        Ok(sent) => sent,
        Err(refusal) => {
            journal_slot.send(draft.refused(refusal.status, refusal.reason));
            return refusal.respond();
        }
    };

    let status = upstream.status();
    let mut response_headers =
        forwardable_response_headers(upstream.headers(), credential.as_bytes());
    // After the allowlist, from the stored row: an upstream's own
    // `x-scarab-connection` was dropped above and cannot stand in for it.
    // A stored name is a DNS-1123 label, so always a valid header value.
    if let Ok(name) = HeaderValue::from_str(&connection.name) {
        response_headers.insert(CONNECTION_HEADER, name);
    }
    journal_slot.send(draft.head(status));

    let cut = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(STREAM_BUFFER_CHUNKS);
    let pump = Pump {
        proxy: proxy.clone(),
        installation_id: installation.id.clone(),
        slot: slot.name.clone(),
        connection: connection.name.clone(),
        credential_ref: connection.credential_ref.clone(),
        credential: credential.into_bytes(),
        cut: cut.clone(),
        unreadable: AtomicU32::new(0),
    };
    tokio::spawn(async move {
        let _permits = (permit, admitted);
        let (bytes, end) = pump.run(upstream, tx).await;
        pump.proxy.journal_end(draft.end(status, bytes, end));
    });

    let mut resp = Response::new(Body::from_stream(body_stream(rx, cut)));
    *resp.status_mut() = status;
    *resp.headers_mut() = response_headers;
    resp.extensions_mut().insert(UpstreamResponse);
    resp
}

/// The connection a request asked for: its slot, its name as sent (already
/// a valid name), and whether the path named it.
struct Wanted<'a> {
    slot: &'a ConnectionSlot,
    connection: &'a str,
    named: bool,
}

/// The 404 for a connection the slot does not hold, whatever the reason:
/// the body names the slot, never another connection it holds.
fn unknown_connection(slot: &ConnectionSlot, connection: &str) -> Refusal {
    Refusal::new(
        StatusCode::NOT_FOUND,
        "unknown connection",
        format!(
            "connection slot `{}` has no connection `{connection}`",
            slot.name
        ),
    )
}

/// The 403 for a suspended connection's call (ADR 0097 §7).
fn suspended(slot: &str, connection: &str) -> Refusal {
    Refusal::new(
        StatusCode::FORBIDDEN,
        "suspended",
        format!("connection `{connection}` of slot `{slot}` is suspended by an org admin"),
    )
}

/// What [`send_upstream`] sent: the bound connection, its credential, the
/// upstream's response head, and the connection's in-flight permit when the
/// door gave none.
struct Sent {
    connection: PluginConnection,
    credential: String,
    response: reqwest::Response,
    admitted: Option<OwnedSemaphorePermit>,
}

/// The bound connection, its credential, and the upstream's response head —
/// or why not. The connection's in-flight permit is taken once its row is
/// read and found not suspended, before its secret is read.
async fn send_upstream(
    proxy: &BrokerProxy,
    installation_id: &str,
    (wanted, permit): (&Wanted<'_>, &ProxyPermit),
    matched: &ReadRequestMatch<'_>,
    method: axum::http::Method,
    mut headers: HeaderMap,
) -> Result<Sent, Refusal> {
    let slot = wanted.slot;
    let connection = proxy.bound_connection(installation_id, wanted).await?;
    let admitted = proxy.admit(permit, installation_id, &connection)?;
    let (connection, credential) = proxy
        .bound_credential(installation_id, wanted, connection)
        .await?;
    // Validated as visible ASCII at bind time; refuse rather than send a
    // malformed header if the store holds anything else.
    let credential = String::from_utf8(credential).map_err(|_| unusable_credential())?;
    let mut bearer = HeaderValue::from_str(&format!("Bearer {credential}"))
        .map_err(|_| unusable_credential())?;
    bearer.set_sensitive(true);

    let url = upstream_url(
        &connection,
        &matched.upstream_path,
        matched.upstream_query.as_deref(),
    )
    .map_err(|e| {
        Refusal::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "destination",
            format!("broker: {e}"),
        )
    })?;
    proxy.check_ip_destination(installation_id, &slot.name, &url)?;
    let client = proxy
        .client(connection.ca_pem.as_deref(), UpstreamHttp::Negotiated)
        .map_err(|e| {
            Refusal::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "client",
                format!(
                    "broker: upstream client for connection `{}`: {e}",
                    slot.name
                ),
            )
        })?;
    headers.insert(header::AUTHORIZATION, bearer);

    match tokio::time::timeout(
        UPSTREAM_HEADERS_TIMEOUT,
        client.request(method, url).headers(headers).send(),
    )
    .await
    {
        Ok(Ok(resp)) => {
            // Deliberate: no Accept-Encoding goes upstream and an encoded
            // body is refused, because the broker reads every body for the
            // credential and cannot read a compressed one. An encoded body
            // here is an upstream that ignored the missing header.
            if response_is_encoded(resp.headers()) {
                tracing::warn!(installation = %installation_id, slot = %slot.name,
                    "broker: the upstream encoded its response; refused");
                return Err(Refusal::new(
                    StatusCode::BAD_GATEWAY,
                    "encoded body",
                    format!(
                        "connection `{}`: the upstream compressed its response, which the broker \
                         cannot check; the broker asks for none",
                        slot.name
                    ),
                ));
            }
            Ok(Sent {
                connection,
                credential,
                response: resp,
                admitted,
            })
        }
        Ok(Err(e)) if denied_destination(&e) => {
            tracing::warn!(installation = %installation_id, slot = %slot.name, error = %e,
                "broker: the bound destination resolves only to addresses the broker does not \
                 connect to");
            Err(denied_destination_refusal(&slot.name))
        }
        Ok(Err(e)) => {
            // The error text names the bound URL: an operator's business,
            // not the Plugin's.
            tracing::warn!(installation = %installation_id, slot = %slot.name, error = %e,
                "broker: upstream request failed");
            Err(Refusal::new(
                StatusCode::BAD_GATEWAY,
                "upstream unreachable",
                format!(
                    "connection `{}`: the upstream could not be reached",
                    slot.name
                ),
            ))
        }
        Err(_) => Err(Refusal::new(
            StatusCode::GATEWAY_TIMEOUT,
            "upstream timeout",
            format!(
                "connection `{}`: the upstream sent no response within {}s",
                slot.name,
                UPSTREAM_HEADERS_TIMEOUT.as_secs()
            ),
        )),
    }
}

fn unusable_credential() -> Refusal {
    Refusal::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "credential unusable",
        "broker: a bound credential is not a valid header value",
    )
}

impl BrokerProxy {
    /// The named connection's binding — that connection's and no other's:
    /// an unbound name is never served another name's binding — refused
    /// while it is suspended. Read on every request, never cached.
    async fn bound_connection(
        &self,
        installation_id: &str,
        wanted: &Wanted<'_>,
    ) -> Result<PluginConnection, Refusal> {
        let slot = wanted.slot;
        match self
            .store
            .connection(installation_id, &slot.name, wanted.connection)
            .await
        {
            Ok(Some(c)) if c.suspended.is_some() => Err(suspended(&slot.name, &c.name)),
            Ok(Some(c)) => Ok(c),
            // The long route names the connection: one the slot does not
            // hold is unknown, as a malformed name is. The short route
            // keeps its 409, so installed plugins see no change.
            Ok(None) if wanted.named => Err(unknown_connection(slot, wanted.connection)),
            Ok(None) => Err(Refusal::new(
                StatusCode::CONFLICT,
                "not bound",
                format!(
                    "connection `{}` is not bound: an org admin has not set its destination and \
                     credential yet",
                    slot.name
                ),
            )),
            Err(e) => {
                tracing::warn!(error = %e, "broker: connection read failed");
                Err(Refusal::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "store busy",
                    "the broker is busy; retry",
                )
                .retry_after(RETRY_AFTER_BUSY_SECS))
            }
        }
    }

    /// `connection`'s credential's bytes. A re-bind between reading the
    /// binding and its secret deletes the secret the binding names; the
    /// binding is then read once more, so a valid re-bind is not mistaken
    /// for a missing credential.
    async fn bound_credential(
        &self,
        installation_id: &str,
        wanted: &Wanted<'_>,
        mut connection: PluginConnection,
    ) -> Result<(PluginConnection, Vec<u8>), Refusal> {
        let slot = wanted.slot;
        let mut reread = false;
        loop {
            if let Some(credential) = self.cached_credential(&connection.credential_ref) {
                return Ok((connection, credential.as_ref().clone()));
            }
            let Some(secrets) = self.secrets.as_deref() else {
                // A misconfiguration, not the Plugin's business: scrubbed to a
                // request id on the way out.
                return Err(Refusal::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "no secret store",
                    "broker: no secret store wired",
                ));
            };
            match secrets
                .get(
                    &plugin_connection_secret_scope(),
                    &connection.credential_ref,
                )
                .await
            {
                Ok(secret) => {
                    self.cache_credential(
                        &connection.credential_ref,
                        Arc::new(secret.value.clone()),
                    );
                    return Ok((connection, secret.value));
                }
                Err(scarab_secrets::SecretError::NotFound) if !reread => {
                    reread = true;
                    connection = self.bound_connection(installation_id, wanted).await?;
                }
                Err(scarab_secrets::SecretError::NotFound) => {
                    tracing::error!(
                        installation = %installation_id,
                        slot = %slot.name,
                        connection = %connection.name,
                        scope = PLUGIN_CONNECTION_CREDENTIALS_ORG,
                        "broker: a bound connection's credential is missing from the secret store"
                    );
                    return Err(Refusal::new(
                        StatusCode::CONFLICT,
                        "credential missing",
                        format!(
                            "connection `{}` has no credential: an org admin must bind it again",
                            slot.name
                        ),
                    ));
                }
                Err(e) => {
                    return Err(Refusal::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "secret store",
                        format!("broker: secret store: {e}"),
                    ))
                }
            }
        }
    }
}
