//! Framed Plugin UI: where a Plugin's pages show on a Run page, what core
//! tells a page about the Run, and the headers every frame answer carries.
//! The handlers are in `crate::api::plugin::frame`.
//!
//! A Plugin that holds `contribute_ui` serves its pages under `/ui/` on its
//! own HTTP server. Core forwards two kinds of request to it, both under
//! `/v1/plugin-frames/<installation id>/`:
//!
//! - a **static** file (`<path>`, not under `api/`): no credential, the same
//!   for every viewer and Run, forwarded to `/ui/<path>` with no context;
//! - a **data** call (`api/<path>`): the frame session's token as
//!   `Authorization: Bearer`, forwarded to `/ui/api/<path>` with the
//!   context of the one Run the session was minted for
//!   ([`scarab_plugin::PLUGIN_FRAME_CONTEXT_HEADER`]).
//!
//! No URL holds a token. The web UI mints a frame session for one viewer,
//! one Run, one place and one installation, and hands its token to the
//! frame in a message.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::http::{header, HeaderMap, HeaderValue};
use base64::Engine;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use scarab_engine::{Db, DbError, EventKind, RunId, StepId, StepRun};
use scarab_plugin::{
    PluginFrameSession, PluginFrameSessionStore, PluginInstallation, PluginStore, PluginStoreError,
    UiExtensionPoint, FRAME_SESSION_IDLE_MS, MAX_LIVE_FRAME_SESSIONS_PER_LOGIN_INSTALLATION,
};

use crate::plugin::endpoint::{EndpointAdmission, PluginEndpointLimits, RequestLimit};

/// The path every frame request is under.
pub const PLUGIN_FRAMES_PATH: &str = "/v1/plugin-frames";
/// The largest context header core sends, base64url included.
pub const MAX_FRAME_CONTEXT_BYTES: usize = 8 * 1024;
/// The largest answer a Plugin may give a frame request.
pub const MAX_FRAME_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// How long a data call's checks stand for the next calls of the same
/// session: a kill, a logout or a lost role reaches a frame within it.
pub const FRAME_CHECK_TTL_MS: i64 = 5_000;
/// The most sessions whose checks one replica keeps at once, and the most
/// whose last passed check it remembers.
const MAX_KEPT_FRAME_CHECKS: usize = 10_000;

// The request limits, each per minute and at once, on one replica.
//
// - A static file is counted against its client address before anything is
//   read for it. Once its installation is read and serves files, it is
//   counted against the address and that installation, and against the
//   installation: a window is made only from an installation that exists,
//   never from an id a caller sent.
// - A data call with a live session is counted against its session and its
//   installation only, never its address: viewers who share an address (a
//   proxy with no client-IP header) do not share a limit.
// - A data call with no token, or one not of the form core mints, is
//   counted against its address and no session is read. A token of that
//   form reserves one of its address's refused tokens before its session is
//   read, given back when the session is found: while they are spent, the
//   address's tokens are refused before their session is read. A token
//   whose session passed its checks in the last [`FRAME_SESSION_IDLE_MS`]
//   reserves none, so junk from a shared address does not refuse its
//   viewers.
//
// Static files and data calls count apart, so a flood of the files nobody
// needs a credential for cannot use up the data calls.
//
// The client address is the connection's peer, or, on a connection from a
// trusted proxy, the address in the header `SCARAB_CLIENT_IP_HEADER` names
// ([`ClientAddresses`]). Behind a proxy or an ingress with no header named,
// the peer is the proxy, so every viewer behind it shares one address.
//
// [`ClientAddresses`]: crate::base::config::ClientAddresses

/// Static file requests from one client address, to any installation id:
/// the most installation reads one address makes.
pub const FRAME_STATIC_ADDRESS_REQUESTS_PER_MINUTE: u32 = 3000;
pub const FRAME_STATIC_ADDRESS_CONCURRENT_REQUESTS: u32 = 64;
/// Static file requests from one client address to one installation.
pub const FRAME_STATIC_ADDRESS_INSTALLATION_REQUESTS_PER_MINUTE: u32 = 600;
pub const FRAME_STATIC_ADDRESS_INSTALLATION_CONCURRENT_REQUESTS: u32 = 32;
/// Static file requests to one installation.
pub const FRAME_STATIC_INSTALLATION_REQUESTS_PER_MINUTE: u32 = 1200;
pub const FRAME_STATIC_INSTALLATION_CONCURRENT_REQUESTS: u32 = 32;
/// Data calls from one client address with no token, or one not of the
/// form core mints.
pub const FRAME_DATA_ADDRESS_REQUESTS_PER_MINUTE: u32 = 600;
pub const FRAME_DATA_ADDRESS_CONCURRENT_REQUESTS: u32 = 32;
/// Tokens from one client address that found no live session.
pub const FRAME_REFUSED_TOKENS_PER_ADDRESS_PER_MINUTE: u32 = 120;
/// Data calls to one installation.
pub const FRAME_DATA_INSTALLATION_REQUESTS_PER_MINUTE: u32 = 1200;
pub const FRAME_DATA_INSTALLATION_CONCURRENT_REQUESTS: u32 = 32;
/// Data calls of one frame session.
pub const FRAME_SESSION_REQUESTS_PER_MINUTE: u32 = 120;
pub const FRAME_SESSION_CONCURRENT_REQUESTS: u32 = 8;

/// The CSP of a frame answer whose own CSP cannot be written: nothing runs,
/// loads or embeds it.
const CLOSED_CSP: &str = "sandbox; default-src 'none'; frame-ancestors 'none'";

/// The media types a static frame answer may have. A data answer is
/// `application/json` only.
const STATIC_MEDIA_TYPES: [&str; 8] = [
    "text/html",
    "text/css",
    "text/javascript",
    "application/javascript",
    "application/json",
    "image/svg+xml",
    "image/png",
    "font/woff2",
];

/// What a browser may not use inside a frame.
const PERMISSIONS_POLICY: &str = "camera=(), microphone=(), geolocation=(), payment=(), usb=(), \
     clipboard-read=(), clipboard-write=(), display-capture=(), fullscreen=()";

/// The SHA-256 (hex) a frame session's token is stored under.
pub fn frame_token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The length of a frame session token: 32 bytes, base64url, unpadded.
const FRAME_TOKEN_CHARS: usize = 43;

/// Is `token` of the form [`new_frame_token`] makes? One that is not is
/// refused without reading a session.
fn is_frame_token(token: &str) -> bool {
    token.len() == FRAME_TOKEN_CHARS
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A fresh frame session token: 32 random bytes, base64url.
fn new_frame_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

// ---------------------------------------------------------------------------
// Where frames are served from, and the headers of every frame answer
// ---------------------------------------------------------------------------

/// The origin frames are served from and the origin of the web UI that
/// embeds them. Every frame URL, the frame's CSP and the web UI's
/// `frame-src` are built from these two, so a deployment can move frames to
/// a domain of their own with one setting (`SCARAB_PLUGIN_FRAME_ORIGIN`).
///
/// Both come from configuration only, never from a request's `Host`.
#[derive(Debug, Clone)]
pub(crate) struct FrameOrigins {
    frame: String,
    ui: String,
}

/// How long a browser may keep a frame answer.
#[derive(Debug, Clone, Copy)]
pub(crate) enum FrameCaching {
    /// A static file: kept, and checked again each use (`no-cache`, with
    /// the Plugin's `etag`).
    Revalidate,
    /// A data answer or a refusal: never kept.
    NoStore,
}

impl FrameOrigins {
    /// `configured` (`SCARAB_PLUGIN_FRAME_ORIGIN`), else the origin of the
    /// web UI at `ui_url`. `Err` when either is not an `http(s)` URL with a
    /// host, or the headers built from them could not be sent: the server
    /// does not start then.
    pub(crate) fn new(configured: Option<&str>, ui_url: &str) -> Result<Self, String> {
        let ui = http_origin(ui_url).ok_or_else(|| {
            format!(
                "the web UI's URL {ui_url:?} (SCARAB_UI_URL, else SCARAB_PUBLIC_URL) is not an \
                 http(s) URL with a host"
            )
        })?;
        let frame = match configured {
            None => ui.clone(),
            Some(raw) => http_origin(raw).ok_or_else(|| {
                format!("SCARAB_PLUGIN_FRAME_ORIGIN {raw:?} is not an http(s) origin")
            })?,
        };
        let origins = Self { frame, ui };
        for built in [origins.csp("0000000000"), origins.frame_src()] {
            HeaderValue::from_str(&built)
                .map_err(|e| format!("a frame header could not be built ({built:?}): {e}"))?;
        }
        Ok(origins)
    }

    /// Where installation `installation_id`'s frame files are: the CSP's
    /// one allowed source.
    fn base(&self, installation_id: &str) -> String {
        format!("{}{PLUGIN_FRAMES_PATH}/{installation_id}/", self.frame)
    }

    /// The URL of installation `installation_id`'s page `entry`.
    pub(crate) fn page_url(&self, installation_id: &str, entry: &str) -> String {
        format!("{}{entry}", self.base(installation_id))
    }

    /// What the web UI's `frame-src` allows: every frame, and nothing else.
    pub(crate) fn frame_src(&self) -> String {
        format!("{}{PLUGIN_FRAMES_PATH}/", self.frame)
    }

    /// The CSP of every answer under installation `installation_id`'s
    /// frame path: a sandbox with script and an opaque origin, every
    /// fetch, script, style, image and font from its own frame path only,
    /// embeddable only by the web UI, no `<base>` and no form posts.
    fn csp(&self, installation_id: &str) -> String {
        let base = self.base(installation_id);
        format!(
            "sandbox allow-scripts; default-src 'none'; script-src {base}; \
             style-src {base} 'unsafe-inline'; img-src {base} data:; font-src {base}; \
             connect-src {base}; frame-ancestors {}; base-uri 'none'; form-action 'none'",
            self.ui
        )
    }

    /// Set the headers core puts on every frame answer, a refusal
    /// included. A frame's fetch is cross-origin from an opaque origin, so
    /// `Access-Control-Allow-Origin: *` lets it read the answer; it never
    /// carries credentials. No `Cross-Origin-Resource-Policy`: a frame's
    /// own script, style and images load from this path. A CSP that cannot
    /// be written (never, for an installation id) is replaced by one that
    /// lets nothing run.
    pub(crate) fn set_headers(
        &self,
        h: &mut HeaderMap,
        installation_id: &str,
        caching: FrameCaching,
    ) {
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_str(&self.csp(installation_id))
                .unwrap_or_else(|_| HeaderValue::from_static(CLOSED_CSP)),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        h.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
        h.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
        h.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        h.insert(
            "permissions-policy",
            HeaderValue::from_static(PERMISSIONS_POLICY),
        );
        h.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(match caching {
                FrameCaching::Revalidate => "no-cache",
                FrameCaching::NoStore => "no-store",
            }),
        );
        h.remove(header::X_FRAME_OPTIONS);
        h.remove("cross-origin-resource-policy");
    }
}

/// The origin (`scheme://host[:port]`) of `url`, if it is an `http(s)` URL
/// with a host.
fn http_origin(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
        .then(|| url.origin().ascii_serialization())
}

// ---------------------------------------------------------------------------
// The frame handle: where frames are served from, their sessions, checks
// and limits
// ---------------------------------------------------------------------------

/// Everything the frame handlers share, built once when the server starts.
pub(crate) struct Frames {
    origins: FrameOrigins,
    /// Frame sessions. `None`: no frame can be minted, and every data call
    /// is a 401.
    sessions: Option<Arc<dyn PluginFrameSessionStore>>,
    /// People sign in (a login session store is wired). Without it (the
    /// dev-insecure posture) nobody has a browser session to mint with.
    login_sessions: bool,
    checks: FrameChecks,
    limits: Arc<PluginEndpointLimits>,
}

impl Frames {
    pub(crate) fn new(
        origins: FrameOrigins,
        sessions: Option<Arc<dyn PluginFrameSessionStore>>,
        login_sessions: bool,
    ) -> Self {
        Self {
            origins,
            sessions,
            login_sessions,
            checks: FrameChecks::default(),
            limits: Arc::default(),
        }
    }

    pub(crate) fn origins(&self) -> &FrameOrigins {
        &self.origins
    }

    /// Can a viewer mint a frame on this server: frame sessions are kept
    /// and people sign in? When not, the Run page lists no frame, since
    /// none could load.
    pub(crate) fn mintable(&self) -> bool {
        self.sessions.is_some() && self.login_sessions
    }

    /// Store `session`, freshly minted, under a new token, and return the
    /// token. `None` when the viewer's login session already holds
    /// [`MAX_LIVE_FRAME_SESSIONS_PER_LOGIN_INSTALLATION`] live sessions of
    /// the same installation.
    pub(crate) async fn mint(
        &self,
        session: &PluginFrameSession,
    ) -> Result<Option<String>, PluginStoreError> {
        let Some(sessions) = self.sessions.as_deref() else {
            return Err(PluginStoreError::Store(
                "no frame session store is wired".into(),
            ));
        };
        let token = new_frame_token();
        let stored = sessions
            .put_frame_session(
                session,
                &frame_token_hash(&token),
                MAX_LIVE_FRAME_SESSIONS_PER_LOGIN_INSTALLATION,
            )
            .await?;
        Ok(stored.then_some(token))
    }

    /// Admit a data call to `installation_id` at `now` with `bearer`, the
    /// token of its `Authorization: Bearer`, from client `address`: its
    /// frame session is live and of that installation, `check` (what else
    /// must hold: the viewer, the installation, the Run) passes and gives
    /// the context to send, and the session and installation limits admit
    /// it. The checks are made at most every [`FRAME_CHECK_TTL_MS`] per
    /// session on this replica; each check slides the session's idle
    /// expiry. The admission is held until the call ends.
    ///
    /// The address counts only a call with no token or one not of the form
    /// core mints (no session is read for it), and a token that finds no
    /// live session. A token whose checks are not kept reserves one of the
    /// address's refused tokens before its session is read, and is refused
    /// when they are spent; the reservation is given back when the session
    /// is found. A token whose session passed its checks in the last
    /// [`FRAME_SESSION_IDLE_MS`] reserves none. A session that is found is
    /// counted before `check` runs, so a session whose checks fail still
    /// spends its own limits.
    pub(crate) async fn admit_data_call<E, F, Fut>(
        &self,
        bearer: Option<&str>,
        address: &str,
        installation_id: &str,
        now: i64,
        check: F,
    ) -> Result<AdmittedDataCall, SessionRefusal<E>>
    where
        F: FnOnce(PluginFrameSession) -> Fut,
        Fut: std::future::Future<Output = Result<String, E>>,
    {
        let Some(token) = bearer.filter(|t| is_frame_token(t)) else {
            self.limits
                .admit_all(&[no_token_limit(address)], Instant::now())
                .map_err(SessionRefusal::Limited)?;
            return Err(SessionRefusal::NoSession);
        };
        let token_hash = frame_token_hash(token);
        if let Some(checked) = self.checks.fresh(&token_hash, now) {
            if checked.session.installation_id != installation_id {
                return Err(self.refused_token(address));
            }
            let admission = self.admit_session(installation_id, &token_hash)?;
            return Ok(AdmittedDataCall {
                checked,
                _admission: admission,
            });
        }
        // Reserved before the read, so concurrent junk cannot read past the
        // budget; kept when the token finds no session.
        let reservation = if self.checks.recently_passed(&token_hash, now) {
            None
        } else {
            Some(
                self.limits
                    .admit_all(&[refused_token_limit(address)], Instant::now())
                    .map_err(SessionRefusal::Limited)?,
            )
        };
        let refused = |reservation: Option<EndpointAdmission>| match reservation {
            Some(_) => SessionRefusal::NoSession,
            None => self.refused_token(address),
        };
        let Some(sessions) = self.sessions.as_deref() else {
            return Err(refused(reservation));
        };
        let session = match sessions.frame_session(&token_hash).await {
            Ok(Some(s)) if s.installation_id == installation_id && s.is_live(now) => s,
            Ok(_) => return Err(refused(reservation)),
            Err(e) => {
                if let Some(r) = reservation {
                    r.refund();
                }
                return Err(SessionRefusal::Store(e));
            }
        };
        if let Some(r) = reservation {
            r.refund();
        }
        let admission = self.admit_session(installation_id, &token_hash)?;
        let context = check(session.clone())
            .await
            .map_err(SessionRefusal::Check)?;
        match sessions.touch_frame_session(&token_hash, now).await {
            Ok(true) => {}
            Ok(false) => return Err(SessionRefusal::NoSession),
            Err(e) => return Err(SessionRefusal::Store(e)),
        }
        let checked = CheckedFrame { session, context };
        self.checks.keep(&token_hash, now, checked.clone());
        Ok(AdmittedDataCall {
            checked,
            _admission: admission,
        })
    }

    /// Count one token from `address` that found no live session and had no
    /// reservation, and say so. A count past the limit is not kept: the
    /// call is refused anyway.
    fn refused_token<E>(&self, address: &str) -> SessionRefusal<E> {
        drop(
            self.limits
                .admit_all(&[refused_token_limit(address)], Instant::now()),
        );
        SessionRefusal::NoSession
    }

    /// Admit a data call of the session whose token hashes to `token_hash`
    /// to installation `installation_id`.
    fn admit_session<E>(
        &self,
        installation_id: &str,
        token_hash: &str,
    ) -> Result<EndpointAdmission, SessionRefusal<E>> {
        self.limits
            .admit_all(
                &[
                    RequestLimit::new(
                        format!("frame-data:{installation_id}"),
                        FRAME_DATA_INSTALLATION_REQUESTS_PER_MINUTE,
                        FRAME_DATA_INSTALLATION_CONCURRENT_REQUESTS,
                        "the plugin's frames are at their request limit",
                    ),
                    RequestLimit::new(
                        format!("frame-session:{token_hash}"),
                        FRAME_SESSION_REQUESTS_PER_MINUTE,
                        FRAME_SESSION_CONCURRENT_REQUESTS,
                        "this frame is at its request limit",
                    ),
                ],
                Instant::now(),
            )
            .map_err(SessionRefusal::Limited)
    }

    /// Delete every frame session of uninstalled installation
    /// `installation_id`. Best-effort: a data call then finds no
    /// installation and is refused anyway, and the sweeper deletes a
    /// session that is no longer live.
    pub(crate) async fn forget_installation(&self, installation_id: &str) {
        let Some(sessions) = self.sessions.as_deref() else {
            return;
        };
        match sessions
            .delete_installation_frame_sessions(installation_id)
            .await
        {
            Ok(0) => {}
            Ok(n) => {
                tracing::info!(
                    installation = installation_id,
                    sessions = n,
                    "frame sessions deleted"
                )
            }
            Err(e) => {
                tracing::warn!(installation = installation_id, error = %e, "frame sessions not deleted")
            }
        }
    }

    /// Admit a static file request from client `address` for installation
    /// id `installation_id`: counted against the address, then `serves`
    /// reads the installation and says whether it serves files (an id that
    /// names nothing does not), then counted against the address and that
    /// installation, and the installation. No window is made from
    /// `installation_id` unless `serves` passes. The admission is held
    /// until the request ends.
    pub(crate) async fn admit_static_file<E, F, Fut>(
        &self,
        address: &str,
        installation_id: &str,
        serves: F,
    ) -> Result<AdmittedStaticFile, StaticRefusal<E>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        let by_address = self
            .limits
            .admit_all(
                &[RequestLimit::by_address(
                    format!("frame-static-address:{address}"),
                    FRAME_STATIC_ADDRESS_REQUESTS_PER_MINUTE,
                    FRAME_STATIC_ADDRESS_CONCURRENT_REQUESTS,
                    "too many plugin frame requests from this address",
                )],
                Instant::now(),
            )
            .map_err(StaticRefusal::Limited)?;
        serves().await.map_err(StaticRefusal::NotServed)?;
        let by_installation = self
            .limits
            .admit_all(
                &[
                    RequestLimit::by_address(
                        format!("frame-static-address:{address}:{installation_id}"),
                        FRAME_STATIC_ADDRESS_INSTALLATION_REQUESTS_PER_MINUTE,
                        FRAME_STATIC_ADDRESS_INSTALLATION_CONCURRENT_REQUESTS,
                        "too many plugin frame requests from this address",
                    ),
                    RequestLimit::new(
                        format!("frame-static:{installation_id}"),
                        FRAME_STATIC_INSTALLATION_REQUESTS_PER_MINUTE,
                        FRAME_STATIC_INSTALLATION_CONCURRENT_REQUESTS,
                        "the plugin's frames are at their request limit",
                    ),
                ],
                Instant::now(),
            )
            .map_err(StaticRefusal::Limited)?;
        Ok(AdmittedStaticFile {
            _admissions: [by_address, by_installation],
        })
    }
}

/// The limit of `address`'s data calls with no token, or one not of the
/// form core mints.
fn no_token_limit(address: &str) -> RequestLimit {
    RequestLimit::by_address(
        format!("frame-data-address:{address}"),
        FRAME_DATA_ADDRESS_REQUESTS_PER_MINUTE,
        FRAME_DATA_ADDRESS_CONCURRENT_REQUESTS,
        "too many plugin frame requests from this address",
    )
}

/// The limit of `address`'s tokens that found no live session.
fn refused_token_limit(address: &str) -> RequestLimit {
    RequestLimit::by_address(
        format!("frame-refused-address:{address}"),
        FRAME_REFUSED_TOKENS_PER_ADDRESS_PER_MINUTE,
        u32::MAX,
        "too many refused frame tokens from this address",
    )
}

/// May a frame answer have `content_type`: a media type of
/// [`STATIC_MEDIA_TYPES`] (`application/json` only, for `data`), with at
/// most a `charset` parameter?
pub(crate) fn passable_content_type(content_type: &str, data: bool) -> bool {
    let mut parts = content_type.split(';');
    let media = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let params_ok = parts.all(|p| {
        p.trim()
            .split_once('=')
            .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("charset"))
    });
    let media_ok = if data {
        media == "application/json"
    } else {
        STATIC_MEDIA_TYPES.contains(&media.as_str())
    };
    params_ok && media_ok
}

// ---------------------------------------------------------------------------
// Where a frame shows
// ---------------------------------------------------------------------------

/// The gates of kind `plugin` of one Run, each with the releaser it names
/// and the connections it chose (ADR 0097 §3).
pub(crate) struct RunPluginGates<'a> {
    gates: Vec<RunPluginGate<'a>>,
}

struct RunPluginGate<'a> {
    step: &'a StepRun,
    releaser: String,
    /// The stored choice: `None` for a gate created before choices were
    /// stored.
    connections: Option<BTreeMap<String, String>>,
}

impl<'a> RunPluginGates<'a> {
    /// Read the releaser and the stored connection choice of every plugin
    /// gate of `steps`, one Run's steps.
    pub(crate) async fn read(
        db: &dyn Db,
        run: &RunId,
        steps: &'a [StepRun],
    ) -> Result<Self, DbError> {
        let mut gates = Vec::new();
        for step in steps
            .iter()
            .filter(|s| s.gate_kind.as_deref() == Some("plugin"))
        {
            if let Some(releaser) = db.gate_releaser(run, &step.step).await? {
                let connections = db.gate_connections(run, &step.step).await?;
                gates.push(RunPluginGate {
                    step,
                    releaser,
                    connections,
                });
            }
        }
        Ok(Self { gates })
    }

    /// The gates the installation named `installation_name` releases.
    pub(crate) fn released_by(&self, installation_name: &str) -> Vec<&'a StepRun> {
        let releaser = scarab_plugin::PluginPrincipal::of(installation_name);
        self.gates
            .iter()
            .filter(|g| g.releaser == releaser.subject())
            .map(|g| g.step)
            .collect()
    }

    /// The connection gate `step` chose in each slot, as Run creation
    /// stored it; `None` when it stored none. Read it through
    /// [`scarab_plugin::chosen_connections`], which reads a slot the choice
    /// does not hold as `default`.
    pub(crate) fn chosen(&self, step: &StepId) -> Option<&BTreeMap<String, String>> {
        self.gates
            .iter()
            .find(|g| &g.step.step == step)
            .and_then(|g| g.connections.as_ref())
    }
}

/// May a frame of an installation whose gates of this Run are `released`
/// show at `point`, for gate `step` (`step_panel` only)? One rule per
/// point.
pub(crate) fn frame_shows(
    point: UiExtensionPoint,
    released: &[&StepRun],
    step: Option<&StepId>,
) -> bool {
    match point {
        UiExtensionPoint::StepPanel => step_panel_shows(released, step),
        UiExtensionPoint::RunPanel => run_panel_shows(released, step),
    }
}

/// Below the pane of a gate step the installation releases.
fn step_panel_shows(released: &[&StepRun], step: Option<&StepId>) -> bool {
    step.is_some_and(|step| released.iter().any(|g| &g.step == step))
}

/// Below the step graph, once per Run, when the installation releases at
/// least one of its gates.
fn run_panel_shows(released: &[&StepRun], step: Option<&StepId>) -> bool {
    step.is_none() && !released.is_empty()
}

/// One frame the Run page may show: an enabled installation's page at a
/// place, for a Run with a gate it releases.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PluginFrameDto {
    pub installation_id: String,
    pub installation_name: String,
    /// `step_panel` or `run_panel`.
    pub point: String,
    /// The gate step's id, for `step_panel`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// The frame's initial height in CSS pixels.
    pub height: u16,
}

/// The frames the Run page of a Run in `org` with `steps` may show: for
/// each installation of `org` that may show a page now
/// ([`scarab_plugin::PluginInstallation::ui_page`]), one
/// `step_panel` frame per gate it releases and one `run_panel` frame.
pub(crate) async fn run_plugin_frames(
    plugins: &dyn PluginStore,
    db: &dyn Db,
    run: &RunId,
    org: &str,
    steps: &[StepRun],
) -> Result<Vec<PluginFrameDto>, String> {
    if !steps
        .iter()
        .any(|s| s.gate_kind.as_deref() == Some("plugin"))
    {
        return Ok(Vec::new());
    }
    let gates = RunPluginGates::read(db, run, steps)
        .await
        .map_err(|e| e.to_string())?;
    let installations = plugins
        .installations(org)
        .await
        .map_err(|e| e.to_string())?;
    let mut frames = Vec::new();
    // One this server cannot read shows no frame.
    for installation in &installations.readable {
        let released = gates.released_by(&installation.name);
        for point in UiExtensionPoint::ALL {
            let Ok(page) = installation.ui_page(point) else {
                continue;
            };
            let places: Vec<Option<&StepId>> = match point {
                UiExtensionPoint::StepPanel => released.iter().map(|g| Some(&g.step)).collect(),
                UiExtensionPoint::RunPanel => vec![None],
            };
            for step in places {
                if frame_shows(point, &released, step) {
                    frames.push(PluginFrameDto {
                        installation_id: installation.id.clone(),
                        installation_name: installation.name.clone(),
                        point: point.as_str().to_string(),
                        step: step.map(|s| s.0.clone()),
                        height: page.height,
                    });
                }
            }
        }
    }
    Ok(frames)
}

// ---------------------------------------------------------------------------
// What a data call tells the Plugin
// ---------------------------------------------------------------------------

/// A gate as the frame context shows it.
#[derive(Debug, Serialize)]
struct GateContext {
    /// Where its current wait stands ([`scarab_engine::GateWaitState`]):
    /// `not_reached`, `open`, `passed`, `failed`, `expired`, `cancelled` or
    /// `skipped`. The Run page's `gate_state` is the same value.
    state: &'static str,
    /// When its current wait ended (Unix ms): its verdict or a cancel.
    resolved_at: Option<i64>,
    /// The inputs its current wait was reached with. Absent before the
    /// wait is reached, and when the context would be too large with them.
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs: Option<Value>,
    /// `true` when its inputs were left out to keep the context within
    /// [`MAX_FRAME_CONTEXT_BYTES`]. Absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    inputs_omitted: bool,
    /// The connection it chose in each slot of the plugin's manifest
    /// (ADR 0097 §3): the name its Step named, or `default`.
    connections: BTreeMap<String, String>,
}

impl GateContext {
    fn drop_inputs(&mut self) {
        if self.inputs.take().is_some() {
            self.inputs_omitted = true;
        }
    }
}

/// One gate of a `run_panel` frame's Run.
#[derive(Debug, Serialize)]
struct RunGateContext {
    step: String,
    attempt: Option<String>,
    #[serde(flatten)]
    gate: GateContext,
}

/// What the context says about the frame's place.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum PlaceContext {
    Step {
        step: String,
        attempt: Option<String>,
        gate: GateContext,
    },
    Run {
        gates: Vec<RunGateContext>,
    },
}

/// The `x-scarab-frame-context` JSON, version 1.
#[derive(Debug, Serialize)]
struct FrameContext<'a> {
    v: u8,
    org: &'a str,
    project: &'a str,
    run: &'a str,
    point: &'static str,
    #[serde(flatten)]
    place: PlaceContext,
}

impl PlaceContext {
    fn drop_inputs(&mut self) {
        match self {
            PlaceContext::Step { gate, .. } => gate.drop_inputs(),
            PlaceContext::Run { gates } => {
                for g in gates {
                    g.gate.drop_inputs();
                }
            }
        }
    }
}

/// `gate` as the context shows it: its current wait's Attempt and state
/// ([`scarab_engine::current_gate_wait`]), and the inputs that wait was
/// reached with, if it was. `steps` are the Run's steps.
async fn gate_context(
    db: &dyn Db,
    run: &RunId,
    gate: &StepRun,
    steps: &[StepRun],
    events: &[EventKind],
    connections: BTreeMap<String, String>,
) -> Result<(Option<String>, GateContext), DbError> {
    let wait = scarab_engine::current_gate_wait(gate, steps, events);
    let inputs = match &wait.attempt {
        Some(attempt) => db.gate_wait_inputs(run, &gate.step, attempt).await?,
        None => None,
    };
    Ok((
        wait.attempt.map(|a| a.0),
        GateContext {
            state: wait.state.as_str(),
            resolved_at: wait.resolved_at.map(|t| t.0),
            inputs,
            inputs_omitted: false,
            connections,
        },
    ))
}

/// Why the context could not be built.
#[derive(Debug)]
pub(crate) enum FrameContextError {
    Db(DbError),
    /// The Run has no tenant, or the session's gate is gone.
    Gone,
    /// Larger than [`MAX_FRAME_CONTEXT_BYTES`] even without inputs.
    TooLarge,
}

impl From<DbError> for FrameContextError {
    fn from(e: DbError) -> Self {
        FrameContextError::Db(e)
    }
}

/// The `x-scarab-frame-context` value of a data call of `session`: the
/// base64url of the context JSON, at most [`MAX_FRAME_CONTEXT_BYTES`]. A
/// `step_panel` session's gate, or every gate of the Run `installation`
/// releases for a `run_panel` one, each with the connection it chose in
/// every slot of the installation's manifest. When the context with inputs
/// is too large, it is sent without them, each gate that had some marked
/// `inputs_omitted: true`.
pub(crate) async fn frame_context(
    db: &dyn Db,
    session: &PluginFrameSession,
    installation: &PluginInstallation,
) -> Result<String, FrameContextError> {
    let run = RunId(session.run_id.clone());
    let (_, project) = db.run_tenant(&run).await?.ok_or(FrameContextError::Gone)?;
    let steps = db.steps_of_run(&run).await?;
    let events = db.events(&run).await?;
    let gates = RunPluginGates::read(db, &run, &steps).await?;
    let released = gates.released_by(&installation.name);
    let chosen = |g: &StepRun| {
        scarab_plugin::chosen_connections(&installation.manifest, gates.chosen(&g.step))
    };
    let mut place = match session.point {
        UiExtensionPoint::StepPanel => {
            let step = session.step.as_deref().ok_or(FrameContextError::Gone)?;
            let gate = released
                .iter()
                .find(|g| g.step.0 == step)
                .ok_or(FrameContextError::Gone)?;
            let (attempt, gate) =
                gate_context(db, &run, gate, &steps, &events, chosen(gate)).await?;
            PlaceContext::Step {
                step: step.to_string(),
                attempt,
                gate,
            }
        }
        UiExtensionPoint::RunPanel => {
            let mut out = Vec::with_capacity(released.len());
            for g in &released {
                let (attempt, gate) = gate_context(db, &run, g, &steps, &events, chosen(g)).await?;
                out.push(RunGateContext {
                    step: g.step.0.clone(),
                    attempt,
                    gate,
                });
            }
            PlaceContext::Run { gates: out }
        }
    };
    let encode = |place: PlaceContext| -> (String, PlaceContext) {
        let context = FrameContext {
            v: 1,
            org: &session.org,
            project: &project,
            run: &session.run_id,
            point: session.point.as_str(),
            place,
        };
        let json = serde_json::to_vec(&context).unwrap_or_default();
        (
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json),
            context.place,
        )
    };
    let (value, rest) = encode(place);
    if value.len() <= MAX_FRAME_CONTEXT_BYTES {
        return Ok(value);
    }
    place = rest;
    place.drop_inputs();
    let (value, _) = encode(place);
    if value.len() <= MAX_FRAME_CONTEXT_BYTES {
        return Ok(value);
    }
    Err(FrameContextError::TooLarge)
}

// ---------------------------------------------------------------------------
// The data call checks, kept for a few seconds
// ---------------------------------------------------------------------------

/// A data call's checks as they stood: the session and the context to send.
#[derive(Debug, Clone)]
struct CheckedFrame {
    session: PluginFrameSession,
    context: String,
}

/// An admitted data call ([`Frames::admit_data_call`]): the context to send,
/// and its place in its session's and installation's limits until it is
/// dropped.
pub(crate) struct AdmittedDataCall {
    checked: CheckedFrame,
    _admission: EndpointAdmission,
}

impl AdmittedDataCall {
    /// The `x-scarab-frame-context` value to send.
    pub(crate) fn context(&self) -> &str {
        &self.checked.context
    }
}

/// An admitted static file request ([`Frames::admit_static_file`]): its
/// place in its limits until it is dropped.
pub(crate) struct AdmittedStaticFile {
    _admissions: [EndpointAdmission; 2],
}

/// Why a static file request is not admitted
/// ([`Frames::admit_static_file`]).
#[derive(Debug)]
pub(crate) enum StaticRefusal<E> {
    /// A request limit refused it, saying why.
    Limited(&'static str),
    /// What the caller's own read refused: the installation serves no file.
    NotServed(E),
}

/// Why a data call is not admitted ([`Frames::admit_data_call`]).
#[derive(Debug)]
pub(crate) enum SessionRefusal<E> {
    /// No live session of this installation has the token, or there is no
    /// token.
    NoSession,
    /// A request limit refused it, saying why.
    Limited(&'static str),
    Store(PluginStoreError),
    /// What the caller's own check refused.
    Check(E),
}

/// The data call checks of each frame session for [`FRAME_CHECK_TTL_MS`],
/// on this replica, by token hash. Checks past their time are dropped at
/// most once per [`FRAME_CHECK_TTL_MS`], and all of them if the replica
/// holds [`MAX_KEPT_FRAME_CHECKS`] fresh ones: they are only a cache.
#[derive(Debug, Default)]
struct FrameChecks {
    kept: Mutex<KeptChecks>,
}

#[derive(Debug, Default)]
struct KeptChecks {
    by_token_hash: HashMap<String, (i64, CheckedFrame)>,
    /// When stale checks were last dropped (Unix ms).
    pruned_at: i64,
    /// When each session last passed its checks (Unix ms), for
    /// [`FRAME_SESSION_IDLE_MS`]: a session unused that long is no longer
    /// live. At most [`MAX_KEPT_FRAME_CHECKS`]; the oldest is forgotten
    /// first.
    passed_at: HashMap<String, i64>,
}

impl FrameChecks {
    /// The checks of the session whose token hashes to `token_hash`, if
    /// they were made less than [`FRAME_CHECK_TTL_MS`] before `now_ms`.
    fn fresh(&self, token_hash: &str, now_ms: i64) -> Option<CheckedFrame> {
        let kept = self
            .kept
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        kept.by_token_hash
            .get(token_hash)
            .filter(|(at, _)| is_fresh(*at, now_ms))
            .map(|(_, c)| c.clone())
    }

    /// Did the session whose token hashes to `token_hash` pass its checks
    /// less than [`FRAME_SESSION_IDLE_MS`] before `now_ms`?
    fn recently_passed(&self, token_hash: &str, now_ms: i64) -> bool {
        let kept = self
            .kept
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        kept.passed_at
            .get(token_hash)
            .is_some_and(|at| now_ms >= *at && now_ms - at < FRAME_SESSION_IDLE_MS)
    }

    /// Keep `checks`, made at `now_ms`, and remember that the session
    /// passed them.
    fn keep(&self, token_hash: &str, now_ms: i64, checks: CheckedFrame) {
        let mut kept = self
            .kept
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if now_ms - kept.pruned_at >= FRAME_CHECK_TTL_MS || now_ms < kept.pruned_at {
            kept.by_token_hash
                .retain(|_, (at, _)| is_fresh(*at, now_ms));
            kept.passed_at
                .retain(|_, at| now_ms >= *at && now_ms - *at < FRAME_SESSION_IDLE_MS);
            kept.pruned_at = now_ms;
        }
        if kept.by_token_hash.len() >= MAX_KEPT_FRAME_CHECKS {
            kept.by_token_hash.clear();
        }
        if kept.passed_at.len() >= MAX_KEPT_FRAME_CHECKS && !kept.passed_at.contains_key(token_hash)
        {
            let oldest = kept
                .passed_at
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(hash, _)| hash.clone());
            if let Some(oldest) = oldest {
                kept.passed_at.remove(&oldest);
            }
        }
        kept.passed_at.insert(token_hash.to_string(), now_ms);
        kept.by_token_hash
            .insert(token_hash.to_string(), (now_ms, checks));
    }

    /// How many checks this replica holds.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.kept
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .by_token_hash
            .len()
    }
}

/// Do checks made at `at` still stand at `now_ms`?
fn is_fresh(at: i64, now_ms: i64) -> bool {
    now_ms >= at && now_ms - at < FRAME_CHECK_TTL_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_csp_allows_only_the_installation_path_and_the_web_ui_as_embedder() {
        let o = FrameOrigins::new(None, "https://ci.example.com/").unwrap();
        let csp = o.csp("0000000001");
        let base = "https://ci.example.com/v1/plugin-frames/0000000001/";
        assert!(csp.starts_with("sandbox allow-scripts; default-src 'none';"));
        for directive in [
            format!("script-src {base};"),
            format!("connect-src {base};"),
            format!("img-src {base} data:;"),
            "frame-ancestors https://ci.example.com;".to_string(),
            "base-uri 'none'; form-action 'none'".to_string(),
        ] {
            assert!(csp.contains(&directive), "{directive} in {csp}");
        }
        assert!(!csp.contains("allow-same-origin"));
        assert_eq!(
            o.page_url("0000000001", "step.html"),
            format!("{base}step.html")
        );
        assert_eq!(o.frame_src(), "https://ci.example.com/v1/plugin-frames/");

        let apart = FrameOrigins::new(Some("https://frames.example.net"), "https://ci.example.com")
            .unwrap();
        assert_eq!(
            apart.frame_src(),
            "https://frames.example.net/v1/plugin-frames/"
        );
        let csp = apart.csp("0000000001");
        assert!(
            csp.contains("connect-src https://frames.example.net/v1/plugin-frames/0000000001/;")
        );
        assert!(csp.contains("frame-ancestors https://ci.example.com;"));
    }

    #[test]
    fn only_listed_media_types_pass() {
        assert!(passable_content_type("text/html; charset=utf-8", false));
        assert!(passable_content_type("application/javascript", false));
        assert!(passable_content_type("Font/WOFF2", false));
        assert!(!passable_content_type("text/plain", false));
        assert!(!passable_content_type("image/svg+xml; foo=bar", false));
        assert!(!passable_content_type("application/octet-stream", false));
        assert!(passable_content_type(
            "application/json; charset=utf-8",
            true
        ));
        assert!(!passable_content_type("text/html", true));
    }

    #[test]
    fn a_token_is_32_random_bytes_and_stored_by_its_hash() {
        let a = new_frame_token();
        let b = new_frame_token();
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert!(a
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
        assert!(is_frame_token(&a));
        assert_eq!(frame_token_hash(&a).len(), 64);
        assert_ne!(frame_token_hash(&a), a);
        for not_one in ["", "short", &format!("{a}x"), &a.replace(&a[..1], "+")] {
            assert!(!is_frame_token(not_one), "{not_one:?}");
        }
    }

    #[test]
    fn checks_stand_for_five_seconds() {
        let checks = FrameChecks::default();
        let session = PluginFrameSession {
            installation_id: "0000000001".into(),
            org: "acme".into(),
            run_id: "r".into(),
            step: None,
            point: UiExtensionPoint::RunPanel,
            principal: "amy".into(),
            browser_session: "h".into(),
            created_at: 0,
            last_used_at: 0,
            expires_at: 1,
        };
        checks.keep(
            "t",
            1_000,
            CheckedFrame {
                session,
                context: "c".into(),
            },
        );
        assert!(checks.fresh("t", 1_000 + FRAME_CHECK_TTL_MS - 1).is_some());
        assert!(checks.fresh("t", 1_000 + FRAME_CHECK_TTL_MS).is_none());
        assert!(checks.fresh("other", 1_000).is_none());

        // A stale check is dropped by the next keep after its time.
        let session = checks.fresh("t", 1_000).unwrap().session;
        checks.keep(
            "u",
            1_000 + FRAME_CHECK_TTL_MS,
            CheckedFrame {
                session,
                context: "c".into(),
            },
        );
        assert_eq!(checks.len(), 1);
        assert!(checks.fresh("u", 1_000 + FRAME_CHECK_TTL_MS).is_some());
    }

    /// Static requests from one address for ids that name nothing are
    /// counted against the address alone: no window is made from an id,
    /// and past the address's minute the next is refused before its read.
    #[tokio::test]
    async fn unknown_installation_ids_make_no_window_and_spend_the_address() {
        let frames = Frames::new(
            FrameOrigins::new(None, "https://ci.example.com").unwrap(),
            None,
            false,
        );
        let reads = std::sync::atomic::AtomicU32::new(0);
        let unknown = || async {
            reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Err::<(), _>("no such installation")
        };
        for n in 0..FRAME_STATIC_ADDRESS_REQUESTS_PER_MINUTE {
            let refused = frames
                .admit_static_file("203.0.113.9", &format!("{n:010x}"), unknown)
                .await;
            assert!(matches!(refused, Err(StaticRefusal::NotServed(_))), "{n}");
        }
        assert_eq!(frames.limits.live_windows(), 1);
        let refused = frames
            .admit_static_file("203.0.113.9", "ffffffffff", unknown)
            .await;
        assert!(matches!(refused, Err(StaticRefusal::Limited(_))));
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::Relaxed),
            FRAME_STATIC_ADDRESS_REQUESTS_PER_MINUTE
        );
        // An installation that serves gets its own windows.
        let admitted = frames
            .admit_static_file("198.51.100.1", "0000000001", || async { Ok::<(), ()>(()) })
            .await;
        assert!(admitted.is_ok());
        assert_eq!(frames.limits.live_windows(), 4);
    }

    #[test]
    fn the_server_refuses_origins_it_cannot_build_frames_from() {
        for (configured, ui) in [
            (None, "not a url"),
            (None, "ftp://ci.example.com"),
            (None, "unix:/run/scarab.sock"),
            (Some("frames.example.net"), "https://ci.example.com"),
        ] {
            assert!(
                FrameOrigins::new(configured, ui).is_err(),
                "{configured:?} {ui}"
            );
        }
    }

    /// The CSP core sets on a frame answer is the one checked in for the
    /// web UI's mock frames (`ui/scarab-web-ui/mock-frames/`), which read
    /// it, with its placeholders `{base}` (the installation's frame path)
    /// and `{ui}` (the web UI's origin) filled.
    #[test]
    fn the_frame_csp_is_the_checked_in_fixture() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../ui/scarab-web-ui/mock-frames/frame-csp.fixture.txt"
        );
        let fixture = std::fs::read_to_string(path).expect("the fixture is there");
        let origins = FrameOrigins::new(
            Some("https://frames.example.net"),
            "https://ci.example.com/app",
        )
        .unwrap();
        let want = fixture
            .trim()
            .replace(
                "{base}",
                "https://frames.example.net/v1/plugin-frames/0123456789/",
            )
            .replace("{ui}", "https://ci.example.com");
        let mut built = HeaderMap::new();
        origins.set_headers(&mut built, "0123456789", FrameCaching::Revalidate);
        assert_eq!(
            built
                .get(header::CONTENT_SECURITY_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some(want.as_str())
        );
    }
}
