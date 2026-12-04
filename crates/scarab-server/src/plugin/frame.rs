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

use std::collections::HashMap;
use std::sync::Mutex;

use axum::http::{header, HeaderMap, HeaderValue};
use base64::Engine;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use scarab_engine::{
    AttemptOutcome, Db, DbError, EventKind, EventPayload, RunId, StepId, StepRun, StepStatus,
};
use scarab_plugin::{
    InstallationState, PluginCapability, PluginFrameSession, PluginInstallation, PluginStore,
    PluginUiContribution, UiExtensionPoint,
};

/// The path every frame request is under.
pub const PLUGIN_FRAMES_PATH: &str = "/v1/plugin-frames";
/// The largest context header core sends, base64url included.
pub const MAX_FRAME_CONTEXT_BYTES: usize = 8 * 1024;
/// The largest answer a Plugin may give a frame request.
pub const MAX_FRAME_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// How long a data call's checks stand for the next calls of the same
/// session: a kill, a logout or a lost role reaches a frame within it.
pub const FRAME_CHECK_TTL_MS: i64 = 5_000;
/// Data calls one frame session may make, per minute and at once, on one
/// replica.
pub const FRAME_SESSION_REQUESTS_PER_MINUTE: u32 = 120;
pub const FRAME_SESSION_CONCURRENT_REQUESTS: u32 = 8;
/// Frame requests, static and data, one installation takes, per minute and
/// at once, on one replica.
pub const FRAME_INSTALLATION_REQUESTS_PER_MINUTE: u32 = 1200;
pub const FRAME_INSTALLATION_CONCURRENT_REQUESTS: u32 = 32;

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

/// A fresh frame session token: 32 random bytes, base64url.
pub(crate) fn new_frame_token() -> String {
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
    /// `configured` (`SCARAB_PLUGIN_FRAME_ORIGIN`, already a bare origin),
    /// else the origin of the web UI at `ui_url`.
    pub(crate) fn new(configured: Option<&str>, ui_url: &str) -> Self {
        let ui = origin_of(ui_url);
        Self {
            frame: configured.map(str::to_string).unwrap_or_else(|| ui.clone()),
            ui,
        }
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
    /// own script, style and images load from this path.
    pub(crate) fn set_headers(
        &self,
        h: &mut HeaderMap,
        installation_id: &str,
        caching: FrameCaching,
    ) {
        if let Ok(v) = HeaderValue::from_str(&self.csp(installation_id)) {
            h.insert(header::CONTENT_SECURITY_POLICY, v);
        }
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

/// The origin (`scheme://host[:port]`) of `url`; `url` without its
/// trailing `/` when it does not parse.
fn origin_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_else(|_| url.trim_end_matches('/').to_string())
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

/// Why an installation shows no frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameUnavailable {
    /// It shows no page at that place: no `contribute_ui`, or no `ui`
    /// entry for it.
    NoPage,
    /// Killed by an admin.
    Killed,
    /// Held by the plugin runtime.
    Held,
}

/// The page `installation` shows at `point`, if it may show one now:
/// enabled, not held, holding `contribute_ui` with a `ui` entry there.
pub(crate) fn page_at(
    installation: &PluginInstallation,
    point: UiExtensionPoint,
) -> Result<&PluginUiContribution, FrameUnavailable> {
    let page = installation
        .manifest
        .capabilities
        .contains(&PluginCapability::ContributeUi)
        .then(|| installation.manifest.ui_at(point))
        .flatten()
        .ok_or(FrameUnavailable::NoPage)?;
    if installation.state != InstallationState::Enabled {
        return Err(FrameUnavailable::Killed);
    }
    if installation.held_by_the_runtime() {
        return Err(FrameUnavailable::Held);
    }
    Ok(page)
}

/// The gates of kind `plugin` of one Run, each with the releaser it names.
pub(crate) struct RunPluginGates<'a> {
    gates: Vec<(&'a StepRun, String)>,
}

impl<'a> RunPluginGates<'a> {
    /// Read the releaser of every plugin gate of `steps`, one Run's steps.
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
                gates.push((step, releaser));
            }
        }
        Ok(Self { gates })
    }

    /// The gates the installation named `installation_name` releases.
    pub(crate) fn released_by(&self, installation_name: &str) -> Vec<&'a StepRun> {
        let releaser = scarab_plugin::PluginPrincipal::of(installation_name);
        self.gates
            .iter()
            .filter(|(_, r)| r == releaser.subject())
            .map(|(s, _)| *s)
            .collect()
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
/// each installation of `org` that may show a page now ([`page_at`]), one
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
    for installation in &installations {
        let released = gates.released_by(&installation.name);
        for point in UiExtensionPoint::ALL {
            let Ok(page) = page_at(installation, point) else {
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
    /// `open`, `passed`, `failed`, `expired` or `not_reached`.
    state: &'static str,
    /// When its latest wait resolved (Unix ms).
    resolved_at: Option<i64>,
    /// The inputs its latest wait was reached with. Absent before the gate
    /// is reached.
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs: Option<Value>,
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
            PlaceContext::Step { gate, .. } => gate.inputs = None,
            PlaceContext::Run { gates } => {
                for g in gates {
                    g.gate.inputs = None;
                }
            }
        }
    }
}

/// The state of `gate`'s latest wait and when it resolved: the verdict the
/// journal recorded for that wait (`expired` when an expiry closed it),
/// else `open` while it waits, else `not_reached`.
fn gate_state(gate: &StepRun, events: &[EventKind]) -> (&'static str, Option<i64>) {
    let Some(latest) = gate.attempts.last() else {
        return ("not_reached", None);
    };
    let mut expired = false;
    let mut verdict = None;
    for e in events {
        match &e.kind {
            EventPayload::GateExpired { step } if step == &gate.step => expired = true,
            EventPayload::GateResolved {
                step,
                attempt,
                passed,
                ..
            } if step == &gate.step => {
                if attempt == &latest.id {
                    let state = match (expired, *passed) {
                        (true, _) => "expired",
                        (false, true) => "passed",
                        (false, false) => "failed",
                    };
                    verdict = Some((state, e.at.0));
                }
                expired = false;
            }
            _ => {}
        }
    }
    match verdict {
        Some((state, at)) => (state, Some(at)),
        None if gate.status == StepStatus::Pending && latest.outcome == AttemptOutcome::Running => {
            ("open", None)
        }
        None => ("not_reached", None),
    }
}

/// `gate` as the context shows it: its latest wait's attempt, state, and
/// the inputs that wait was reached with, if it was.
async fn gate_context(
    db: &dyn Db,
    run: &RunId,
    gate: &StepRun,
    events: &[EventKind],
) -> Result<(Option<String>, GateContext), DbError> {
    let (state, resolved_at) = gate_state(gate, events);
    let latest = gate.attempts.last();
    let inputs = match latest {
        Some(a) => db.gate_wait_inputs(run, &gate.step, &a.id).await?,
        None => None,
    };
    Ok((
        latest.map(|a| a.id.0.clone()),
        GateContext {
            state,
            resolved_at,
            inputs,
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
/// `step_panel` session's gate, or every gate of the Run its installation
/// (named `installation_name`) releases for a `run_panel` one. When the
/// context with inputs is too large, it is sent without them.
pub(crate) async fn frame_context(
    db: &dyn Db,
    session: &PluginFrameSession,
    installation_name: &str,
) -> Result<String, FrameContextError> {
    let run = RunId(session.run_id.clone());
    let (_, project) = db.run_tenant(&run).await?.ok_or(FrameContextError::Gone)?;
    let steps = db.steps_of_run(&run).await?;
    let events = db.events(&run).await?;
    let gates = RunPluginGates::read(db, &run, &steps).await?;
    let released = gates.released_by(installation_name);
    let mut place = match session.point {
        UiExtensionPoint::StepPanel => {
            let step = session.step.as_deref().ok_or(FrameContextError::Gone)?;
            let gate = released
                .iter()
                .find(|g| g.step.0 == step)
                .ok_or(FrameContextError::Gone)?;
            let (attempt, gate) = gate_context(db, &run, gate, &events).await?;
            PlaceContext::Step {
                step: step.to_string(),
                attempt,
                gate,
            }
        }
        UiExtensionPoint::RunPanel => {
            let mut out = Vec::with_capacity(released.len());
            for g in &released {
                let (attempt, gate) = gate_context(db, &run, g, &events).await?;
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
pub(crate) struct CheckedFrame {
    pub(crate) session: PluginFrameSession,
    pub(crate) context: String,
}

/// The data call checks of each frame session for [`FRAME_CHECK_TTL_MS`],
/// on this replica, by token hash.
#[derive(Debug, Default)]
pub(crate) struct FrameChecks {
    checked: Mutex<HashMap<String, (i64, CheckedFrame)>>,
}

impl FrameChecks {
    /// The checks of the session whose token hashes to `token_hash`, if
    /// they were made less than [`FRAME_CHECK_TTL_MS`] before `now_ms`.
    pub(crate) fn fresh(&self, token_hash: &str, now_ms: i64) -> Option<CheckedFrame> {
        let checked = self
            .checked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        checked
            .get(token_hash)
            .filter(|(at, _)| now_ms - at < FRAME_CHECK_TTL_MS && now_ms >= *at)
            .map(|(_, c)| c.clone())
    }

    /// Keep `checks`, made at `now_ms`.
    pub(crate) fn keep(&self, token_hash: &str, now_ms: i64, checks: CheckedFrame) {
        let mut checked = self
            .checked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if checked.len() > 10_000 {
            checked.retain(|_, (at, _)| now_ms - *at < FRAME_CHECK_TTL_MS);
        }
        checked.insert(token_hash.to_string(), (now_ms, checks));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_csp_allows_only_the_installation_path_and_the_web_ui_as_embedder() {
        let o = FrameOrigins::new(None, "https://ci.example.com/");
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

        let apart = FrameOrigins::new(Some("https://frames.example.net"), "https://ci.example.com");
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
        assert_eq!(frame_token_hash(&a).len(), 64);
        assert_ne!(frame_token_hash(&a), a);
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
    }
}
