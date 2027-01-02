//! Step-up confirmation (ADR-0073): the route classification ([`ops`]), the
//! route table the guard reads ([`guard`]), the one decision both the guard
//! and the conditional handlers use ([`GuardCtx::require`]); the
//! StepUpConfirmationRequest a machine raises and its replay ([`requests`]);
//! and the operator's passkey break-glass and grant that no route reaches
//! ([`admin`]). The endpoints and the guard middleware are `api::step_up`.
//!
//! A StepUpConfirmation is a WebAuthn assertion a human makes in a browser
//! session. A **window** confirmation covers that cookie session's
//! window-mode operations for 5 minutes from the moment of confirming (never
//! extended). An **action** confirmation covers exactly one always-ask
//! operation, identified by its digest, once. An API token or a session
//! presented as `Bearer` never satisfies either.

pub mod admin;
pub mod guard;
pub mod ops;
pub mod requests;
mod service;
/// What the step-up handlers read of the server's state.
pub(crate) mod state;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_identity::{
    security_event_kind as kind, ChallengePurpose, Passkey, PasskeyStore, SecurityEvent,
    WebauthnChallenge,
};
use scarab_webauthn::{CredentialDescriptor, WebauthnError};

pub(crate) use service::{
    append_best_effort, Actor, PasskeyStanding, RequestBegin, RequestEvidence,
};
pub use service::{
    StepUpService, REQUEST_INTERRUPTED_AFTER_MS, REQUEST_REPLAY_TIMEOUT_MS, RETENTION_CALLER,
};

pub use ops::{Class, Mode, Op, OpInput, OpSummary, OrgOf, ProjectOf, Recorded, StepUpMachineUse};

use crate::auth::Caller;
use crate::base::error::{ApiError, JsonBody};
use scarab_engine::Clock;

/// The label `K_digest` is derived under from the active KEK (ADR-0073 §4):
/// the action digest is an HMAC under it, so the digest of a body holding a
/// credential cannot be brute-forced from the database.
pub const DIGEST_KEY_LABEL: &str = "scarab-step-up-digest/v1";

/// The label the identity-link binding key is derived under: a link flow's
/// state cookie carries `HMAC(K_link, state, session_hash, provider,
/// expires_at)`, which only the guarded `POST /v1/me/identities/link` can
/// mint (the cookie is unsigned, so a bare session hash would let any cookie
/// holder forge a link flow).
pub const LINK_KEY_LABEL: &str = "scarab-identity-link/v1";

/// Where a refusal with no passkey sends the human.
pub const ENROLL_URL: &str = "/settings/security?enroll=1";

/// Whether step-up is enforced in this process.
#[derive(Clone, Default)]
pub enum StepUpPolicy {
    /// Not enforced: `SCARAB_DEV_INSECURE`, and every hand-built test state
    /// (`AppState::new`'s default). Crown jewels run as before.
    #[default]
    Off,
    /// Enforced (production): ADR-0073 in full.
    Enforce(Arc<StepUpService>),
}

impl StepUpPolicy {
    pub fn is_enforced(&self) -> bool {
        matches!(self, StepUpPolicy::Enforce(_))
    }

    pub(crate) fn service(&self) -> Option<&Arc<StepUpService>> {
        match self {
            StepUpPolicy::Enforce(svc) => Some(svc),
            StepUpPolicy::Off => None,
        }
    }
}

/// How long one refusal-coalescing window lasts.
pub const REFUSAL_WINDOW_MS: i64 = 60 * 1000;
/// How many `step_up.refused` events one refusal key ([`refusal_key`])
/// records per window. The rest are counted, not written; the next one recorded
/// carries the count (`detail.suppressed_before`).
pub const REFUSALS_PER_WINDOW: u32 = 5;
/// The most refusal keys ([`refusal_key`]) coalesced at once.
/// Past it (after dropping every closed window) a new key's refusals are
/// recorded uncoalesced — never dropped.
const MAX_REFUSAL_KEYS: usize = 10_000;

/// What one refusal is coalesced by: (org, subject, caller, operation,
/// `detail.reason`, `detail.probed_by`). The Org is in it so one Org's
/// refusals never suppress — or carry the count of — another's. The target
/// is not: it is free text the caller picks (a secret's name), so keying on
/// it would let one caller write unbounded refusals by varying it.
///
/// `detail.probed_by` (empty for every other refusal) is the principal who
/// probed a request that is not theirs: that row is the request OWNER's
/// event (its subject is the owner, its caller label `session:cookie` for
/// every human), so without the prober in the key a decoy prober could burn
/// the owner's window and the newest-row-per-target flush would write only
/// the decoy, laundering the real prober out of the owner's and the Org's
/// log (redteam R2-U4). Keying on it rather than adding it to the
/// distinct-target list: that list is capped at five entries, so five decoy
/// accounts would still hide a sixth; a key of its own is touched only by
/// that prober. It does not lift the bound: the prober is an authenticated
/// principal, never caller-chosen text, and each prober's own refusal row
/// is already a key of its own, so this at most doubles a prober's rows.
type StepUpRefusalKey = [String; 6];

fn refusal_key(event: &SecurityEvent) -> StepUpRefusalKey {
    let detail = |k: &str| {
        event
            .detail
            .get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    [
        event.org.clone().unwrap_or_default(),
        event.subject.clone(),
        event.caller.clone(),
        event.op.clone().unwrap_or_default(),
        detail("reason"),
        detail("probed_by"),
    ]
}

/// Rate-limits and coalesces `step_up.refused` events in this process
/// (git-bug e582326): the log is append-only and never pruned, so a caller
/// hammering a refused operation must not be able to grow it without bound.
/// It fails toward recording: a refusal it cannot coalesce is written, and
/// a closed window's suppressed count is written to its own Org's log.
#[derive(Default)]
pub(crate) struct StepUpRefusalLimiter {
    state: Mutex<StepUpRefusalLimiterState>,
}

#[derive(Default)]
struct StepUpRefusalLimiterState {
    buckets: std::collections::HashMap<StepUpRefusalKey, StepUpRefusalBucket>,
    /// When closed windows were last swept (at most once a window).
    last_sweep: i64,
}

struct StepUpRefusalBucket {
    window_start: i64,
    recorded: u32,
    /// The refusals suppressed in this window, one entry per distinct
    /// target in first-seen order, at most [`MAX_SUPPRESSED_TARGETS`]: so a
    /// burst of decoys cannot hide the one target actually probed among
    /// them (redteam auth-6), while a caller varying the target still
    /// writes a bounded number of rows.
    suppressed: Vec<SuppressedRefusals>,
    /// Refusals suppressed for targets past the first
    /// [`MAX_SUPPRESSED_TARGETS`] distinct ones: counted only.
    suppressed_other_targets: u64,
}

/// The suppressed refusals of one target in one window.
struct SuppressedRefusals {
    /// The newest of them — written, carrying the rest of the count, when
    /// the window closes.
    newest: SecurityEvent,
    count: u64,
}

/// How many distinct targets one key's closed window writes a row for.
const MAX_SUPPRESSED_TARGETS: usize = 5;

impl StepUpRefusalBucket {
    fn new(window_start: i64) -> Self {
        Self {
            window_start,
            recorded: 0,
            suppressed: Vec::new(),
            suppressed_other_targets: 0,
        }
    }

    /// Refusal `event` at `now` in this key's window: recorded (onto `out`,
    /// after the rows its suppressed refusals drain to) while the window
    /// has room, suppressed and counted after that. A closed window starts
    /// a new one.
    fn admit(&mut self, now: i64, mut event: SecurityEvent, out: &mut Vec<SecurityEvent>) {
        if window_closed(self.window_start, now) {
            self.window_start = now;
            self.recorded = 0;
        }
        if self.recorded < REFUSALS_PER_WINDOW {
            self.recorded += 1;
            out.extend(self.drain(Some(&mut event)));
            out.push(event);
        } else {
            self.suppress(event);
        }
    }

    fn suppress(&mut self, event: SecurityEvent) {
        if let Some(s) = self
            .suppressed
            .iter_mut()
            .find(|s| s.newest.target == event.target)
        {
            s.count += 1;
            s.newest = event;
        } else if self.suppressed.len() < MAX_SUPPRESSED_TARGETS {
            self.suppressed.push(SuppressedRefusals {
                newest: event,
                count: 1,
            });
        } else {
            self.suppressed_other_targets += 1;
        }
    }

    /// The closed window's suppressed refusals: for each distinct target
    /// the newest, carrying how many others of that target it stands for
    /// (`detail.suppressed_before`). `carrier` is a refusal of this key
    /// about to be recorded: the count of its own target rides on it
    /// instead of a row of its own (the returned count). Refusals of
    /// targets past the cap are counted on the last row
    /// (`detail.suppressed_other_targets`), or on the carrier when there is
    /// no row.
    fn drain(&mut self, mut carrier: Option<&mut SecurityEvent>) -> Vec<SecurityEvent> {
        let mut rows = Vec::new();
        for s in std::mem::take(&mut self.suppressed) {
            match carrier.as_deref_mut() {
                Some(c) if c.target == s.newest.target => {
                    insert_detail(c, "suppressed_before", s.count);
                }
                _ => {
                    let mut e = s.newest;
                    if s.count > 1 {
                        insert_detail(&mut e, "suppressed_before", s.count - 1);
                    }
                    rows.push(e);
                }
            }
        }
        let other = std::mem::take(&mut self.suppressed_other_targets);
        if other > 0 {
            if let Some(e) = rows.last_mut().or(carrier) {
                insert_detail(e, "suppressed_other_targets", other);
            }
        }
        rows
    }
}

/// How far before a window's start a refusal may be stamped and still count
/// in that window. A refusal's `at` is stamped before the limiter's lock
/// (and, for a probe, before an earlier append is awaited), so concurrent
/// refusals reach it slightly out of order; treating each such inversion as
/// a clock step opened a fresh budget per inversion (redteam R2-U6). One
/// second covers that reordering (lock wait plus a task's scheduling and
/// one store append) with margin, while the auth-7 cost it brings back is
/// bounded by it: a real clock step back of at most this much merely
/// lengthens the current window by at most 1 s of its 60 s.
const REFUSAL_CLOCK_SKEW_MS: i64 = 1000;

/// Has the window that opened at `start` closed by `now`? Also when the
/// wall clock stepped back past its start by more than
/// [`REFUSAL_CLOCK_SKEW_MS`] (an NTP step, a VM resume): the window is then
/// over, not merely longer, else every refusal of a key that used its
/// budget is suppressed until the clock catches up (redteam auth-7). A
/// smaller step back is reordering, not a clock step, and counts in the
/// current window. The limiter keeps the event's clock rather than a
/// monotonic one so its windows line up with the times the log records.
fn window_closed(start: i64, now: i64) -> bool {
    start - now > REFUSAL_CLOCK_SKEW_MS || now - start >= REFUSAL_WINDOW_MS
}

fn insert_detail(event: &mut SecurityEvent, key: &str, n: u64) {
    if let Some(d) = event.detail.as_object_mut() {
        d.insert(key.into(), n.into());
    }
}

impl StepUpRefusalLimiter {
    /// The events to append for refusal `event`: none (suppressed, counted),
    /// the refusal itself (carrying `detail.suppressed_before` when its key
    /// dropped some of its target since its last recorded one, preceded by
    /// a row per other target dropped), and every other key's closed
    /// window's suppressed refusals still pending — so a burst followed by
    /// silence is still written, in its own Org's log, the next time any
    /// refusal reaches the limiter.
    pub(crate) fn admit(&self, event: SecurityEvent) -> Vec<SecurityEvent> {
        let now = event.at;
        let key = refusal_key(&event);
        let mut st = self.state.lock().unwrap();
        let mut out = Vec::new();
        let full = !st.buckets.contains_key(&key) && st.buckets.len() >= MAX_REFUSAL_KEYS;
        if full || window_closed(st.last_sweep, now) {
            st.last_sweep = now;
            // This key's own count rides on this refusal instead (below).
            st.buckets.retain(|k, b| {
                if *k == key || !window_closed(b.window_start, now) {
                    return true;
                }
                out.extend(b.drain(None));
                false
            });
        }
        if !st.buckets.contains_key(&key) && st.buckets.len() >= MAX_REFUSAL_KEYS {
            tracing::warn!("step_up.refused: too many distinct refusers; recording uncoalesced");
            out.push(event);
            return out;
        }
        st.buckets
            .entry(key)
            .or_insert_with(|| StepUpRefusalBucket::new(now))
            .admit(now, event, &mut out);
        out
    }
}

/// Which of `admins` hold no usable passkey — every crown jewel is refused
/// for them until they enroll one. The one count behind the boot line and
/// the Org summary.
pub async fn admins_without_passkey(
    passkeys: &dyn PasskeyStore,
    admins: &[String],
) -> Result<Vec<String>, scarab_identity::IdentityError> {
    let with = passkeys.principals_with_passkeys(admins).await?;
    Ok(admins
        .iter()
        .filter(|a| !with.contains(*a))
        .cloned()
        .collect())
}

/// The bootstrap owners entries, as admins a passkey can be counted for
/// (git-bug 08d676d).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BootstrapOwnerEntries {
    /// The Principals the entries name — a merged id followed to the live
    /// Principal, under which its passkeys are stored; an id nobody has
    /// signed in as yet kept as is (it holds no passkey, and will need one).
    pub principals: std::collections::BTreeSet<String>,
    /// Entries that match only a verified email at login (`a@b`,
    /// `<provider>:a@b`) and name no Principal: no passkey is ever stored
    /// under one, so counting them as admins without a passkey would count
    /// them for good. Reported separately.
    pub email_matchers: Vec<String>,
}

/// Split `entries` into [`BootstrapOwnerEntries`]. A store error keeps the entry as
/// is (the old, conservative count) rather than dropping it.
pub async fn resolve_owner_entries(
    identities: Option<&dyn scarab_identity::IdentityStore>,
    entries: &[String],
) -> BootstrapOwnerEntries {
    let mut out = BootstrapOwnerEntries::default();
    for entry in entries {
        let resolved = match identities {
            Some(store) => match scarab_identity::resolve_principal(store, entry).await {
                Ok(found) => found,
                Err(e) => {
                    tracing::warn!(error = %e, entry = %entry, "step-up: could not resolve an owners entry");
                    Some(entry.clone())
                }
            },
            None => None,
        };
        match resolved {
            Some(principal) => {
                out.principals.insert(principal);
            }
            None if crate::base::config::is_email_owner_entry(entry) => {
                out.email_matchers.push(entry.clone())
            }
            None => {
                out.principals.insert(entry.clone());
            }
        }
    }
    out
}

/// The boot log line for owners entries that only match by email, if any.
pub fn step_up_owner_matchers_line(email_matchers: usize) -> Option<String> {
    (email_matchers > 0).then(|| {
        format!(
            "step-up: {email_matchers} owners entries match by verified email only and are not \
             counted above (a passkey is held by the Principal the human signs in as)"
        )
    })
}

/// The boot log line (ADR-0073 §8).
pub fn step_up_boot_line(admins_without_passkey: usize) -> String {
    format!("step-up enforced; {admins_without_passkey} admins have no passkey")
}

/// The fail-closed composition the server refuses to boot without
/// (ADR-0073 §8): outside the dev escape hatch, a wired login means
/// enforced step-up.
pub fn check_step_up_composition(
    dev_insecure: bool,
    oauth_configured: bool,
    enforced: bool,
) -> Result<(), String> {
    if !dev_insecure && oauth_configured && !enforced {
        return Err("OAuth login is wired without step-up enforcement outside \
                    SCARAB_DEV_INSECURE; refusing to start (ADR-0073 §8)"
            .into());
    }
    Ok(())
}

/// The challenge that was actually sent for a stored challenge row, or
/// `None` for a row this binary did not write.
pub(crate) fn sent_challenge(row: &WebauthnChallenge) -> Option<[u8; 32]> {
    let nonce: [u8; 32] = row.nonce.as_slice().try_into().ok()?;
    let digest: Option<[u8; 32]> = match &row.action_digest {
        Some(d) => Some(d.as_slice().try_into().ok()?),
        None => None,
    };
    Some(scarab_webauthn::action_challenge(&nonce, digest.as_ref()))
}

/// `allowCredentials` / `excludeCredentials` for `passkeys`.
pub(crate) fn descriptors(passkeys: &[Passkey]) -> Vec<CredentialDescriptor> {
    passkeys
        .iter()
        .map(|p| CredentialDescriptor {
            id: p.credential_id.clone(),
            transports: p.transports.clone(),
        })
        .collect()
}

/// `N` bytes from the OS RNG. The composition root's randomness: the
/// WebAuthn crate is handed every challenge, never asked to make one.
pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    rand::rngs::OsRng.fill_bytes(&mut b);
    b
}

/// A 128-bit random, URL-safe id.
pub(crate) fn random_id() -> String {
    URL_SAFE_NO_PAD.encode(random_bytes::<16>())
}

pub(crate) fn store_err(e: scarab_identity::IdentityError) -> ApiError {
    ApiError::Db(scarab_engine::DbError::Other(format!("step-up store: {e}")))
}

/// A refusal the ceremony endpoints answer with: a status and a `code` a
/// client can branch on.
pub(crate) fn ceremony_error(
    status: StatusCode,
    code: &'static str,
    message: impl Into<String>,
) -> ApiError {
    ApiError::Coded {
        status,
        code,
        message: message.into(),
    }
}

pub(crate) fn webauthn_refused(e: WebauthnError) -> ApiError {
    ceremony_error(StatusCode::BAD_REQUEST, e.code(), e.to_string())
}

pub(crate) fn challenge_invalid() -> ApiError {
    ceremony_error(
        StatusCode::BAD_REQUEST,
        "challenge_invalid",
        "the challenge is unknown, already used, expired, or from another session",
    )
}

/// A fresh event row; the caller fills in the links it has. An event made
/// while a StepUpConfirmationRequest is being replayed is linked to that
/// request here, so no replayed operation's event can miss the link.
pub(crate) fn event(
    kind: &str,
    subject: &str,
    caller: String,
    org: Option<String>,
    now: i64,
) -> SecurityEvent {
    SecurityEvent {
        seq: 0,
        id: random_id(),
        org,
        at: now,
        kind: kind.to_string(),
        subject: subject.to_string(),
        caller,
        op: None,
        target: None,
        confirmation_id: None,
        request_id: requests::replay_authority().map(|a| a.request_id.clone()),
        passkey_id: None,
        session_hash: None,
        detail: serde_json::json!({}),
    }
}

/// An event `kind` of `caller`'s operation `op` on `target`: [`event`] with
/// the caller's session. `org` is the Org whose log it lands in, one the
/// caller holds a role in ([`holds_role_in`](crate::auth::roles::holds_role_in)).
pub(crate) fn caller_event(
    caller: &Caller,
    kind: &str,
    op: &Op,
    org: Option<String>,
    target: &str,
    now: i64,
) -> SecurityEvent {
    let mut ev = event(
        kind,
        &caller.principal.subject,
        caller.event_label(),
        org,
        now,
    );
    ev.op = Some(op.id.to_string());
    ev.target = Some(target.to_string()).filter(|t| !t.is_empty());
    ev.session_hash = caller.session.as_ref().map(|s| s.id_hash.clone());
    ev
}

/// The `op.completed` event of an operation whose store records it
/// ([`Recorded::InTransaction`]), for the store to append with the change.
/// `target` is what the operation's own [`Op::target`] names, part by part.
pub(crate) fn change_event(
    caller: &Caller,
    op: &Op,
    org: Option<String>,
    target: &[&str],
    confirmation: Option<String>,
    now: i64,
) -> SecurityEvent {
    let target = ops::escape_invisible(&target.join("/"));
    let mut ev = caller_event(caller, kind::OP_COMPLETED, op, org, &target, now);
    ev.confirmation_id = confirmation;
    ev
}

/// What a window or action challenge minted by [`require`] keeps as its
/// `summary`: the operation, the Org the guard resolved for it, and what the
/// human is asked to confirm. The confirm endpoint reads it back, so the
/// `step_up.confirmed` event lands in that Org's log and names the operation.
///
/// Each field reads on its own: a stored key that is missing or not the
/// expected type leaves only that field empty (`None`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StepUpChallengeContext {
    /// The operation id (`secret.put`). Always written.
    #[serde(default, deserialize_with = "ops::stored_opt_string")]
    pub(crate) op: Option<String>,
    #[serde(default, deserialize_with = "ops::stored_opt_string")]
    pub(crate) org: Option<String>,
    /// Always written.
    #[serde(default)]
    pub(crate) summary: Option<OpSummary>,
}

impl StepUpChallengeContext {
    /// The JSON a challenge row stores.
    pub(crate) fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("a challenge context serializes")
    }

    /// The context `row` was minted with. `None` for a challenge minted
    /// without one (a window opened from the Security page).
    pub(crate) fn of(row: &WebauthnChallenge) -> Option<Self> {
        let stored = row.summary.clone()?;
        match serde_json::from_value(stored) {
            Ok(context) => Some(context),
            Err(e) => {
                tracing::warn!(challenge = %row.id, error = %e, "a challenge's stored context does not read");
                None
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The refusal (403 step_up_required)
// ---------------------------------------------------------------------------

/// A WebAuthn challenge ready for `navigator.credentials.*`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct WebauthnChallengeDto {
    /// Pass back with the credential.
    pub id: String,
    /// `PublicKeyCredentialRequestOptionsJSON` (or `…CreationOptionsJSON`
    /// for enrollment) — feed it to `parse*OptionsFromJSON`.
    #[schema(value_type = Object)]
    pub public_key: serde_json::Value,
    /// Unix ms after which the challenge is refused.
    pub expires_at: i64,
}

/// The body of a `403 step_up_required`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct StepUpRefusal {
    /// Always `step_up_required`.
    pub code: &'static str,
    pub message: String,
    /// `window` (a 5-minute window will do), `action` (confirm this exact
    /// action) or `enroll` (no passkey yet).
    pub mode: &'static str,
    /// The operation id (`secret.put`).
    pub op: &'static str,
    /// What is being confirmed, redacted.
    pub summary: OpSummary,
    /// A cookie session with a passkey: the ready challenge to answer at
    /// `POST /v1/me/step-up`, then retry the request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub challenge: Option<WebauthnChallengeDto>,
    /// Mode `enroll`: where to enroll a passkey.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enroll_url: Option<String>,
    /// Mode `enroll`: until when this session's login is fresh enough to
    /// enroll a first passkey (absent = it is not; log in again).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fresh_login_until: Option<i64>,
    /// An API token or Bearer-session caller: the one-time link its human
    /// confirms this exact operation at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmation_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

impl Actor {
    /// `caller` as [`StepUpService`] knows it.
    pub(crate) fn of(caller: &Caller) -> Self {
        Actor {
            subject: caller.principal.subject.clone(),
            display_name: caller.principal.display_name.clone(),
            label: caller.event_label(),
            session_hash: caller.session.as_ref().map(|s| s.id_hash.clone()),
        }
    }
}

impl StepUpRefusal {
    /// This refusal as the `403 step_up_required` it is answered with.
    pub(crate) fn into_api_error(self) -> ApiError {
        match JsonBody::of(&self) {
            Ok(body) => ApiError::StepUpRequired(body),
            Err(e) => e,
        }
    }
}

const MSG_CONFIRM: &str = "This needs a step-up confirmation: confirm with your passkey.";
const MSG_ENROLL: &str = "This needs a step-up confirmation, and you have no passkey yet: \
     enroll one first (from a browser login made in the last 5 minutes).";
/// Every passkey of the caller is flagged as a suspected clone.
pub(crate) const MSG_FLAGGED_RESET: &str = "This needs a step-up confirmation, and every passkey \
     you had is flagged as possibly cloned. Ask an Owner of your Org to reset your passkeys, \
     then enroll a new one.";
const MSG_MACHINE: &str = "This needs a step-up confirmation by a human with a passkey. An API \
     token or a session presented as Bearer can never give one.";
const MSG_REPLAY_MISMATCH: &str = "This is not the operation that was confirmed: a confirmed \
     request runs exactly once, exactly as it was raised.";
const MSG_PLUGIN: &str = "This needs a step-up confirmation by a human with a passkey; a plugin \
     has no human and cannot raise one.";

// ---------------------------------------------------------------------------
// GuardCtx: what the guard prepared for one governed request
// ---------------------------------------------------------------------------

/// Whether a governed request's step-up question has been answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ticket {
    Unresolved,
    /// Not needed (a tightening, or step-up is off).
    Exempt(&'static str),
    /// Not needed, and the request changes nothing: there is nothing to
    /// record.
    Unchanged(&'static str),
    /// Satisfied, by this confirmation (`None`: step-up is off).
    Authorised(Option<String>),
}

/// The request as the guard prepared it for a step-up decision.
#[derive(Clone)]
pub(crate) struct Prepared {
    pub(crate) svc: Arc<StepUpService>,
    pub(crate) caller: Caller,
    pub(crate) org: Option<String>,
    /// The scope the request names (its Org from its path, query, body or
    /// run, narrowed to the Project its handler authorizes at, if any),
    /// whether or not the caller holds a role there — what a token's scope
    /// must cover before a request is raised. `org` is its Org, kept only
    /// for a member.
    pub(crate) requested_scope: Option<scarab_identity::Scope>,
    pub(crate) summary: OpSummary,
    pub(crate) digest: [u8; 32],
    // The raw request, kept for a StepUpConfirmationRequest (ADR-0073 §6):
    // the concrete path, the raw query and the body bytes exactly as sent,
    // so a replay rebuilds a request with the same digest.
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) query: String,
    pub(crate) body: Bytes,
    /// The request's `Idempotency-Key` header and no other, so that a request
    /// run once it is confirmed is the mint its sender named.
    pub(crate) idempotency_key: HeaderMap,
    /// The clock every decision about the request reads.
    pub(crate) clock: Arc<dyn Clock>,
    /// The UI's base URL, which a raised request's confirmation link is
    /// built on.
    pub(crate) ui_url: String,
}

impl Prepared {
    /// A fresh event about this request: its caller, Org and session, the
    /// operation `op` and what it acts on (`target`).
    pub(crate) fn event(&self, kind: &str, op: &Op, target: &str, now: i64) -> SecurityEvent {
        caller_event(&self.caller, kind, op, self.org.clone(), target, now)
    }

    /// [`event`](Self::event) for a `step_up.refused`, its detail naming the
    /// step-up `mode` and the `reason`. A caller adds any other detail.
    pub(crate) fn refused_event(
        &self,
        op: &Op,
        target: &str,
        mode: &str,
        reason: &str,
        now: i64,
    ) -> SecurityEvent {
        let mut ev = self.event(kind::STEP_UP_REFUSED, op, target, now);
        ev.detail = serde_json::json!({ "mode": mode, "reason": reason });
        ev
    }
}

/// Inserted into a request by the guard. A Conditional route's handler
/// answers it with [`require`](GuardCtx::require),
/// [`exempt`](GuardCtx::exempt) or [`unchanged`](GuardCtx::unchanged) before
/// it writes. A 2xx answer with the question unanswered is a bug: a debug
/// build panics, a release build logs `guard.not_consulted`. Any other
/// handler may name what it did, for the record the guard writes.
#[derive(Clone)]
pub struct GuardCtx {
    pub(crate) op: &'static Op,
    /// `None` when step-up is off.
    pub(crate) prepared: Option<Arc<Prepared>>,
    pub(crate) ticket: Arc<Mutex<Ticket>>,
    /// What the handler adds to the operation's `op.completed` event: what
    /// it did, beyond the status (what a cascade delete deleted).
    pub(crate) completed_detail: Arc<Mutex<serde_json::Map<String, serde_json::Value>>>,
    /// The last part of the target the handler named
    /// ([`name_target`](GuardCtx::name_target)).
    pub(crate) named: Arc<Mutex<Option<String>>>,
    /// The handler made the change although it answers an error
    /// ([`changed_despite_error`](GuardCtx::changed_despite_error)).
    pub(crate) changed_despite_error: Arc<AtomicBool>,
}

impl GuardCtx {
    pub(crate) fn off(op: &'static Op) -> Self {
        Self {
            op,
            prepared: None,
            ticket: Arc::new(Mutex::new(Ticket::Unresolved)),
            completed_detail: Arc::default(),
            named: Arc::default(),
            changed_despite_error: Arc::default(),
        }
    }

    /// The change was made outside Scarab, and the answer is an error for
    /// what came after it. The guard records the operation all the same,
    /// with the status of that answer.
    pub(crate) fn changed_despite_error(&self) {
        self.changed_despite_error.store(true, Ordering::Relaxed);
    }

    /// Name the last part of the operation's target when the request holds
    /// it in a form the catalog cannot read: a Policy sent as YAML names
    /// itself only once parsed (`acme` → `acme/no-forks`), and a Policy
    /// updated or deleted by id is named by its stored name after the id
    /// (`acme/<id>` → `acme/<id>/no-forks`). It is added to the summary's
    /// target in the step-up and in `op.completed`.
    pub(crate) fn name_target(&self, last: &str) {
        *self.named.lock().unwrap() = Some(ops::escape_invisible(last));
    }

    /// `base`, the target the catalog read from the request, with what the
    /// handler named after it.
    pub(crate) fn target(&self, base: &str) -> String {
        match &*self.named.lock().unwrap() {
            Some(last) if base.is_empty() => last.clone(),
            Some(last) => format!("{base}/{last}"),
            None => base.to_string(),
        }
    }

    /// Record `value` under `key` in this operation's `op.completed` event
    /// (written by the guard once the handler answers). An operation its
    /// store records ([`Recorded::InTransaction`]) gets one for it too, to
    /// say what the store's events do not.
    pub(crate) fn note_completed(&self, key: &str, value: serde_json::Value) {
        self.completed_detail
            .lock()
            .unwrap()
            .insert(key.to_string(), value);
    }

    pub(crate) fn ticket(&self) -> Ticket {
        self.ticket.lock().unwrap().clone()
    }

    /// The StepUpConfirmation that authorised this operation, once it has —
    /// what a handler links its own event to.
    pub(crate) fn confirmation_id(&self) -> Option<String> {
        match self.ticket() {
            Ticket::Authorised(id) => id,
            _ => None,
        }
    }

    /// The change is a crown jewel: demand a step-up, failing closed.
    /// `loosenings` (each a human sentence) replace the summary's changes
    /// when non-empty, so the human confirms what actually loosens.
    pub(crate) async fn require(&self, loosenings: Vec<String>) -> Result<(), ApiError> {
        let Some(p) = &self.prepared else {
            *self.ticket.lock().unwrap() = Ticket::Exempt("step-up is off");
            return Ok(());
        };
        let mut summary = p.summary.clone();
        summary.target = self.target(&summary.target);
        if !loosenings.is_empty() {
            summary.changes = loosenings;
        }
        let confirmation = authorise(self.op, p, &summary, self.op.mode()).await?;
        *self.ticket.lock().unwrap() = Ticket::Authorised(confirmation);
        Ok(())
    }

    /// Demand a confirmation of exactly this request, used once, whatever
    /// the operation's own mode: a live window does not satisfy it, and it
    /// opens none. `changes` are what the human confirms, and the
    /// confirmation is bound to them too: the same request after someone
    /// else's write may change other things, and asks again. For a caller whose
    /// authority rests on each change being confirmed, so it is refused
    /// where step-up is off.
    pub(crate) async fn require_for_this_change(
        &self,
        changes: Vec<String>,
    ) -> Result<(), ApiError> {
        let Some(p) = &self.prepared else {
            return Err(ApiError::Forbidden);
        };
        let mut summary = p.summary.clone();
        summary.target = self.target(&summary.target);
        summary.changes = changes.iter().map(|c| ops::escape_invisible(c)).collect();
        let shown = summary.changes.join("\n");
        let bound = Prepared {
            digest: p.svc.digest(&[&p.digest[..], shown.as_bytes()].concat()),
            ..Prepared::clone(p)
        };
        let confirmation = authorise(self.op, &bound, &summary, Mode::AlwaysAsk).await?;
        *self.ticket.lock().unwrap() = Ticket::Authorised(confirmation);
        Ok(())
    }

    /// [`require`](Self::require), with `notes` (each a `label = value`
    /// line) put right after the summary's first change: what the handler
    /// read from its state that the request does not say, such as the
    /// commit a library version was fetched at. A replay re-reads them, so
    /// a note that changed since the human confirmed refuses it.
    pub(crate) async fn require_noting(&self, notes: Vec<String>) -> Result<(), ApiError> {
        let Some(p) = &self.prepared else {
            *self.ticket.lock().unwrap() = Ticket::Exempt("step-up is off");
            return Ok(());
        };
        let mut summary = p.summary.clone();
        summary.target = self.target(&summary.target);
        let at = summary.changes.len().min(1);
        summary
            .changes
            .splice(at..at, notes.iter().map(|n| ops::escape_invisible(n)));
        let confirmation = authorise(self.op, p, &summary, self.op.mode()).await?;
        *self.ticket.lock().unwrap() = Ticket::Authorised(confirmation);
        Ok(())
    }

    /// The change does not loosen anything: no step-up.
    pub(crate) fn exempt(&self, why: &'static str) {
        *self.ticket.lock().unwrap() = Ticket::Exempt(why);
    }

    /// The request changes nothing: no step-up, and the guard records
    /// nothing. One that was confirmed keeps its confirmation, and its
    /// record.
    pub(crate) fn unchanged(&self, why: &'static str) {
        let mut ticket = self.ticket.lock().unwrap();
        if !matches!(*ticket, Ticket::Authorised(_)) {
            *ticket = Ticket::Unchanged(why);
        }
    }
}

/// [`require`] and, when it is satisfied, the `op.authorised` event —
/// written BEFORE the operation runs and fail-closed: an operation whose
/// authorisation cannot be recorded does not run (503).
pub(crate) async fn authorise(
    op: &'static Op,
    p: &Prepared,
    summary: &OpSummary,
    mode: Mode,
) -> Result<Option<String>, ApiError> {
    let confirmation = require(op, p, summary, mode).await?;
    let now = p.clock.now().await.0;
    let mut ev = p.event(kind::OP_AUTHORISED, op, &summary.target, now);
    ev.confirmation_id = confirmation.clone();
    ev.detail = serde_json::json!({ "summary": summary });
    if let Err(e) = p.svc.record_or_fail(&ev).await {
        tracing::error!(
            error = %e,
            event = %ev.for_server_log(),
            "op.authorised could not be recorded; refusing"
        );
        return Err(ApiError::Unavailable(
            "the security event log is unavailable, so this operation was not performed".into(),
        ));
    }
    Ok(confirmation)
}

/// The one step-up decision (ADR-0073 §3–§6), for the guard and the
/// conditional handlers alike, in `mode`. `Ok(confirmation id)` when
/// satisfied; a refusal is `403 step_up_required` and is recorded
/// (`step_up.refused`, best-effort).
pub(crate) async fn require(
    op: &'static Op,
    p: &Prepared,
    summary: &OpSummary,
    mode: Mode,
) -> Result<Option<String>, ApiError> {
    let svc = &p.svc;
    let caller = &p.caller;
    let now = p.clock.now().await.0;
    let refusal = |message: &str, mode_str: &'static str| StepUpRefusal {
        code: "step_up_required",
        message: message.to_string(),
        mode: mode_str,
        op: op.id,
        summary: summary.clone(),
        challenge: None,
        enroll_url: None,
        fresh_login_until: None,
        confirmation_url: None,
        request_id: None,
        expires_at: None,
    };

    // A Plugin acting for its caller through PluginApi (ADR-0086 §4): a
    // delegated call never raises a StepUpConfirmationRequest and is never
    // satisfied by one, so text injected into what a Plugin reads cannot send
    // its caller confirmation links, and an agent never approves a gate.
    // PluginApi serves no operation that can need one; this refuses one that
    // reaches here anyway.
    if let Some(installation) = &caller.plugin_installation {
        let reason = "delegated call";
        let ev = p.refused_event(op, &summary.target, mode.as_str(), reason, now);
        svc.record_refusal(ev).await;
        return Err(ApiError::Coded {
            status: axum::http::StatusCode::FORBIDDEN,
            code: "delegated_call_never_steps_up",
            message: format!(
                "{} needs a step-up, and a call a plugin (installation {installation}) makes \
                 for its caller never raises or satisfies one; do it from a signed-in browser",
                op.label
            ),
        });
    }

    // A StepUpConfirmationRequest being replayed (ADR-0073 §6): its human
    // confirmed exactly one operation and one digest. Nothing else — another
    // operation, or the same one with any byte changed — is satisfied, so a
    // request can never be widened. Nor can the state it lands on: every
    // change it would make NOW (a conditional handler re-judges its
    // loosenings against the current state) must be one the human saw.
    // (The task-local is set only by the confirm endpoint, around its own
    // replay; no request can set it.)
    if let Some(authority) = requests::replay_authority() {
        if authority.op_id == op.id
            && authority.digest.as_slice() == p.digest.as_slice()
            && summary
                .changes
                .iter()
                .all(|c| authority.changes.contains(c))
        {
            return Ok(Some(authority.confirmation_id.clone()));
        }
        return refuse(
            op,
            p,
            refusal(MSG_REPLAY_MISMATCH, mode.as_str()),
            "replay does not match the confirmed request",
        )
        .await;
    }

    // An API token, a session presented as Bearer, or (fail-closed) a
    // caller with no session at all: a window or action confirmation never
    // stands for it (ADR-0073 §5, §7).
    if !caller.is_browser_session() {
        if caller
            .principal
            .subject
            .starts_with(scarab_plugin::PLUGIN_PRINCIPAL_PREFIX)
        {
            // A PluginPrincipal has no human: no request, ever.
            return refuse(op, p, refusal(MSG_PLUGIN, mode.as_str()), "plugin").await;
        }
        // An API token or a Bearer session raises a StepUpConfirmationRequest
        // for its human, and the refusal carries the one-time link.
        if let Some(requester) = requests::requester_of(caller) {
            // …unless it could never execute the operation: then a plain
            // refusal, and no request for its human.
            if let Err(why) = requests::requestable(op, p) {
                return refuse_unrequestable(op, p, &summary.target, mode, why).await;
            }
            let r = refusal(MSG_MACHINE, mode.as_str());
            return requests::raise(op, p, summary, requester, r).await;
        }
        return refuse(op, p, refusal(MSG_MACHINE, mode.as_str()), "machine").await;
    }
    let session = caller
        .session
        .as_ref()
        .expect("a browser session has session facts");
    let subject = caller.principal.subject.as_str();

    let passkeys = match svc.passkey_standing(subject).await? {
        PasskeyStanding::Usable { usable, .. } => usable,
        // Flagged passkeys need an Owner reset, not a new first enrollment
        // (git-bug 7c6338f).
        PasskeyStanding::AllFlagged(_) => {
            return refuse(
                op,
                p,
                refusal(MSG_FLAGGED_RESET, "enroll"),
                "passkeys flagged",
            )
            .await;
        }
        PasskeyStanding::Never => {
            let mut r = refusal(MSG_ENROLL, "enroll");
            r.enroll_url = Some(ENROLL_URL.to_string());
            r.fresh_login_until = session.fresh_login_until.filter(|t| *t > now);
            return refuse(op, p, r, "no passkey").await;
        }
    };

    if let Some(id) = svc
        .standing_confirmation(&session.id_hash, subject, mode, &p.digest, now)
        .await?
    {
        return Ok(Some(id));
    }

    // Not satisfied: hand back a ready challenge, committed to this action
    // (always-ask) or opening a window.
    let (purpose, digest) = match mode {
        Mode::Window => (ChallengePurpose::Window, None),
        Mode::AlwaysAsk => (ChallengePurpose::Action, Some(p.digest)),
    };
    let (row, sent) = svc
        .mint_challenge(
            subject,
            &session.id_hash,
            purpose,
            digest,
            None,
            None,
            Some(
                StepUpChallengeContext {
                    op: Some(op.id.to_string()),
                    org: p.org.clone(),
                    summary: Some(summary.clone()),
                }
                .to_value(),
            ),
            now,
        )
        .await?;
    let mut r = refusal(MSG_CONFIRM, mode.as_str());
    r.challenge = Some(WebauthnChallengeDto {
        id: row.id.clone(),
        public_key: svc.assertion_options(&sent, &passkeys),
        expires_at: row.expires_at,
    });
    refuse(op, p, r, "not confirmed").await
}

/// Record the refusal (best-effort: the refusal stands even if the event
/// cannot be written) and return it.
async fn refuse<T>(
    op: &'static Op,
    p: &Prepared,
    refusal: StepUpRefusal,
    reason: &str,
) -> Result<T, ApiError> {
    refuse_with(op, p, refusal, reason, None).await
}

/// [`refuse`], linked to the StepUpConfirmationRequest it raised.
pub(crate) async fn refuse_with<T>(
    op: &'static Op,
    p: &Prepared,
    refusal: StepUpRefusal,
    reason: &str,
    request_id: Option<String>,
) -> Result<T, ApiError> {
    let now = p.clock.now().await.0;
    let mut ev = p.refused_event(op, &refusal.summary.target, refusal.mode, reason, now);
    match request_id {
        // Linked to the request it raised: always recorded (bounded by the
        // pending caps, and the request's evidence).
        Some(id) => {
            ev.request_id = Some(id);
            p.svc.record(ev).await;
        }
        None => p.svc.record_refusal(ev).await,
    }
    Err(refusal.into_api_error())
}

/// A machine caller's operation it could never execute (ADR-0073 §6): no
/// request is raised; the refusal is recorded (best-effort) and answered as
/// a plain 403 naming why. `target` is the summary's, with what the
/// handler named ([`GuardCtx::name_target`]).
async fn refuse_unrequestable<T>(
    op: &'static Op,
    p: &Prepared,
    target: &str,
    mode: Mode,
    why: requests::Unrequestable,
) -> Result<T, ApiError> {
    let now = p.clock.now().await.0;
    let ev = p.refused_event(op, target, mode.as_str(), why.code(), now);
    p.svc.record_refusal(ev).await;
    Err(ApiError::Coded {
        status: axum::http::StatusCode::FORBIDDEN,
        code: why.code(),
        message: why.message(op),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_testkit::InMemoryPasskeys;

    /// No database is needed: a closed pool takes nothing.
    /// Kills: a record the server itself could not write, in no number that an
    /// alert can read; the stores' own counts left out of `/metrics`.
    #[tokio::test]
    async fn records_the_logs_did_not_take_are_on_metrics() {
        use crate::auth::sign_ins::SignIns;
        use scarab_identity::{LoginKind, SignInRefusal, SignInVia};

        let shown = || {
            let mut out = String::new();
            crate::base::metrics::render(&mut out);
            ["security_events", "sign_in_records"].map(|what| {
                let series = format!("\nscarab_{what}_lost_total ");
                let value = out.split(&series).nth(1).expect(what);
                value.lines().next().unwrap().parse::<u64>().unwrap()
            })
        };
        let pool = sqlx::PgPool::connect_lazy("postgres://127.0.0.1:1/none").unwrap();
        pool.close().await;
        let log = Arc::new(scarab_db_postgres::PostgresDb::with_pool(pool));
        assert_eq!(shown(), [0, 0], "shown before anything is lost");

        let ev = event("repair.refused", "amy", "session".into(), None, 1);
        append_best_effort(log.as_ref(), &ev).await;
        SignIns::new(log)
            .refused(
                SignInRefusal::NoLoginStarted,
                SignInVia::default(),
                LoginKind::Browser,
                1,
            )
            .await;
        assert_eq!(shown(), [1, 1]);
    }

    #[test]
    fn the_boot_line_is_the_criterion_text() {
        assert_eq!(
            step_up_boot_line(2),
            "step-up enforced; 2 admins have no passkey"
        );
    }

    #[test]
    fn login_without_step_up_refuses_to_boot_outside_dev_insecure() {
        assert!(check_step_up_composition(false, true, false).is_err());
        assert!(check_step_up_composition(false, true, true).is_ok());
        assert!(check_step_up_composition(true, true, false).is_ok());
        assert!(check_step_up_composition(false, false, false).is_ok());
    }

    fn refusal(
        org: &str,
        subject: &str,
        caller: &str,
        op: &str,
        reason: &str,
        at: i64,
    ) -> SecurityEvent {
        let mut e = event(
            kind::STEP_UP_REFUSED,
            subject,
            caller.into(),
            Some(org.into()),
            at,
        );
        e.op = Some(op.into());
        e.detail = serde_json::json!({ "reason": reason });
        e
    }

    /// `Some(n)` = recorded alone, carrying `n` suppressed (0 = none);
    /// `None` = suppressed. Panics if anything else was flushed with it.
    fn admit_one(l: &StepUpRefusalLimiter, e: SecurityEvent) -> Option<u64> {
        let mut out = l.admit(e);
        assert!(out.len() <= 1, "unexpected flush: {out:?}");
        out.pop()
            .map(|e| e.detail["suppressed_before"].as_u64().unwrap_or(0))
    }

    #[test]
    fn the_refusal_limiter_admits_five_a_window_per_key_and_carries_the_rest() {
        let l = StepUpRefusalLimiter::default();
        let k = |org: &str, s: &str, c: &str, op: &str, r: &str, at| refusal(org, s, c, op, r, at);
        let amy = |at| {
            k(
                "acme",
                "amy",
                "api_token:t1",
                "secret.put",
                "outside_token_scope",
                at,
            )
        };
        for _ in 0..REFUSALS_PER_WINDOW {
            assert_eq!(admit_one(&l, amy(0)), Some(0));
        }
        assert_eq!(admit_one(&l, amy(1)), None);
        assert_eq!(admit_one(&l, amy(REFUSAL_WINDOW_MS - 1)), None);
        // Another reason, operation, caller, subject or Org has its own budget.
        let t = "api_token:t1";
        assert_eq!(
            admit_one(&l, k("acme", "amy", t, "secret.put", "plugin", 2)),
            Some(0)
        );
        assert_eq!(
            admit_one(&l, k("acme", "amy", t, "secret.delete", "x", 2)),
            Some(0)
        );
        assert_eq!(
            admit_one(&l, k("acme", "amy", "session:cookie", "secret.put", "x", 2)),
            Some(0)
        );
        assert_eq!(
            admit_one(
                &l,
                k("acme", "bob", t, "secret.put", "outside_token_scope", 2)
            ),
            Some(0)
        );
        // The next window: the first recorded carries the two dropped.
        assert_eq!(admit_one(&l, amy(REFUSAL_WINDOW_MS)), Some(2));
        assert_eq!(admit_one(&l, amy(REFUSAL_WINDOW_MS)), Some(0));
    }

    /// Review S3/F9: one Org's refusals never suppress another Org's, and
    /// the suppressed count lands in the Org it was suppressed in.
    #[test]
    fn the_refusal_limiter_keys_by_org() {
        let l = StepUpRefusalLimiter::default();
        let r =
            |org: &str, at| refusal(org, "amy", "session:cookie", "secret.put", "no_window", at);
        for _ in 0..REFUSALS_PER_WINDOW + 3 {
            l.admit(r("acme", 0));
        }
        // org B is recorded however hard org A was hammered.
        assert_eq!(admit_one(&l, r("beta", 1)), Some(0));
        // A's count rides on A's next refusal, never on B's.
        let out = l.admit(r("acme", REFUSAL_WINDOW_MS));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].org.as_deref(), Some("acme"));
        assert_eq!(out[0].detail["suppressed_before"], 3);
    }

    /// Review S3: a burst followed by silence still writes its count, in its
    /// own Org's log, the next time any refusal reaches the limiter.
    #[test]
    fn a_closed_windows_suppressed_count_is_flushed_without_its_key_returning() {
        let l = StepUpRefusalLimiter::default();
        let r =
            |org: &str, op: &str, at| refusal(org, "amy", "session:cookie", op, "no_window", at);
        for i in 0..REFUSALS_PER_WINDOW + 4 {
            l.admit(r("acme", "secret.put", i as i64));
        }
        // Inside the window nothing is flushed.
        assert_eq!(l.admit(r("beta", "binding.put", 10)).len(), 1);
        let out = l.admit(r("beta", "binding.put", REFUSAL_WINDOW_MS + 10));
        assert_eq!(out.len(), 2, "{out:?}");
        let flushed = out
            .iter()
            .find(|e| e.org.as_deref() == Some("acme"))
            .unwrap();
        assert_eq!(flushed.op.as_deref(), Some("secret.put"));
        // The newest suppressed refusal, carrying the other three.
        assert_eq!(flushed.at, (REFUSALS_PER_WINDOW + 3) as i64);
        assert_eq!(flushed.detail["suppressed_before"], 3);
        // Flushed once.
        assert_eq!(
            l.admit(r("beta", "binding.put", 2 * REFUSAL_WINDOW_MS + 20))
                .len(),
            1
        );
    }

    /// Redteam auth-6: a target probed between decoys is written when the
    /// window closes — one row per distinct suppressed target, capped, the
    /// rest counted — and never as the decoy's count.
    #[test]
    fn a_closed_window_keeps_the_distinct_targets_it_suppressed() {
        let l = StepUpRefusalLimiter::default();
        let r = |target: &str, at| {
            let mut e = refusal(
                "acme",
                "amy",
                "session:cookie",
                "secret.put",
                "no_window",
                at,
            );
            e.target = Some(target.into());
            e
        };
        for _ in 0..REFUSALS_PER_WINDOW {
            assert_eq!(l.admit(r("DECOY", 0)).len(), 1);
        }
        assert!(l.admit(r("PROD", 1)).is_empty());
        assert!(l.admit(r("DECOY", 2)).is_empty());
        assert!(l.admit(r("DECOY", 3)).is_empty());
        // Past the cap of distinct targets: counted, not written.
        for i in 0..MAX_SUPPRESSED_TARGETS + 2 {
            assert!(l.admit(r(&format!("T{i}"), 4)).is_empty());
        }
        let out = l.admit(r("DECOY", REFUSAL_WINDOW_MS));
        let targets: Vec<_> = out.iter().map(|e| e.target.clone().unwrap()).collect();
        assert_eq!(targets, ["PROD", "T0", "T1", "T2", "DECOY"], "{out:?}");
        assert!(out[0].detail.get("suppressed_before").is_none());
        // The decoys' count rides on the next decoy recorded.
        assert_eq!(out.last().unwrap().detail["suppressed_before"], 2);
        // T3..T6 (four) are past the cap.
        assert_eq!(out[3].detail["suppressed_other_targets"], 4);
    }

    /// Redteam auth-7: after the wall clock steps back, a key that used its
    /// budget is recorded again at once (a new window), not muted until the
    /// clock passes the old window.
    #[test]
    fn a_clock_step_back_opens_a_new_window() {
        let l = StepUpRefusalLimiter::default();
        let r = |at| {
            refusal(
                "acme",
                "amy",
                "session:cookie",
                "secret.put",
                "no_window",
                at,
            )
        };
        let t = 10 * REFUSAL_WINDOW_MS;
        for _ in 0..REFUSALS_PER_WINDOW {
            assert_eq!(admit_one(&l, r(t)), Some(0));
        }
        assert_eq!(admit_one(&l, r(t)), None);
        // Ten minutes back: recorded, carrying the one suppressed.
        assert_eq!(admit_one(&l, r(t - 10 * 60 * 1000)), Some(1));
        assert_eq!(admit_one(&l, r(t - 10 * 60 * 1000)), Some(0));
    }

    /// Redteam R2-U6: a refusal stamped slightly before its window's start
    /// (stamped before the lock, admitted out of order) counts in that
    /// window; only a step back past the skew allowance opens a new one.
    #[test]
    fn reordering_within_the_skew_allowance_stays_in_the_window() {
        let l = StepUpRefusalLimiter::default();
        let r = |at| {
            refusal(
                "acme",
                "amy",
                "session:cookie",
                "secret.put",
                "no_window",
                at,
            )
        };
        let t = 10 * REFUSAL_WINDOW_MS;
        for _ in 0..REFUSALS_PER_WINDOW {
            assert_eq!(admit_one(&l, r(t)), Some(0));
        }
        assert_eq!(admit_one(&l, r(t - 1)), None);
        assert_eq!(admit_one(&l, r(t - REFUSAL_CLOCK_SKEW_MS)), None);
        // Past the allowance it is a clock step: recorded, carrying both.
        assert_eq!(admit_one(&l, r(t - REFUSAL_CLOCK_SKEW_MS - 1)), Some(2));
    }

    /// Review F9/S3: with every key live, a new key's refusal is recorded
    /// (uncoalesced), never dropped.
    #[test]
    fn a_full_refusal_limiter_records_rather_than_drops() {
        let l = StepUpRefusalLimiter::default();
        for i in 0..MAX_REFUSAL_KEYS {
            l.admit(refusal(
                "acme",
                &format!("s{i}"),
                "session:cookie",
                "secret.put",
                "x",
                0,
            ));
        }
        let fresh = || refusal("acme", "newcomer", "session:cookie", "secret.put", "x", 1);
        assert_eq!(admit_one(&l, fresh()), Some(0));
        assert_eq!(admit_one(&l, fresh()), Some(0));
        // Once the old windows close they are pruned and the newcomer is
        // coalesced again.
        for _ in 0..REFUSALS_PER_WINDOW {
            l.admit(refusal(
                "acme",
                "newcomer",
                "session:cookie",
                "secret.put",
                "x",
                REFUSAL_WINDOW_MS,
            ));
        }
        assert!(l.admit(fresh_at(REFUSAL_WINDOW_MS)).is_empty());

        fn fresh_at(at: i64) -> SecurityEvent {
            refusal("acme", "newcomer", "session:cookie", "secret.put", "x", at)
        }
    }

    #[tokio::test]
    async fn owners_entries_resolve_to_principals_or_are_email_matchers() {
        use scarab_identity::{IdentityStore, ProviderIdentity};
        let ids = scarab_testkit::InMemoryIdentities::new();
        let ident = |p: &str, x: &str, h: &str| ProviderIdentity {
            provider: p.into(),
            external_id: x.into(),
            handle: h.into(),
            email: None,
            email_verified: false,
            display_name: None,
        };
        // A handle may itself hold an `@`: it names the Principal.
        let bob = ids
            .sign_in(
                &ident("gh", "1", "bob@home"),
                "bob@home",
                scarab_identity::Placeholder::Never,
                0,
            )
            .await
            .unwrap();
        let entries: Vec<String> = ["bob@home", "boss@acme.test", "gh:x@y.z", "nobody-yet"]
            .map(String::from)
            .to_vec();
        let got = resolve_owner_entries(Some(&ids), &entries).await;
        // The handle resolves to the Principal's id; an entry nobody holds
        // is kept as typed.
        let mut want = vec![bob.id, "nobody-yet".to_string()];
        want.sort();
        assert_eq!(got.principals.into_iter().collect::<Vec<_>>(), want);
        assert_eq!(got.email_matchers, vec!["boss@acme.test", "gh:x@y.z"]);
        // With no identity store, only the shape decides.
        let got = resolve_owner_entries(None, &entries).await;
        assert_eq!(got.email_matchers.len(), 3);
        assert_eq!(got.principals.len(), 1);
        assert_eq!(step_up_owner_matchers_line(0), None);
    }

    #[tokio::test]
    async fn admins_without_a_passkey_are_counted() {
        let passkeys = InMemoryPasskeys::new();
        passkeys
            .insert(&Passkey {
                id: "pk1".into(),
                principal: "amy".into(),
                credential_id: vec![1, 2, 3],
                public_key_cose: vec![4],
                alg: -7,
                sign_count: 0,
                label: "Laptop".into(),
                transports: vec![],
                aaguid: None,
                backup_eligible: false,
                backup_state: false,
                created_at: 1,
                created_session_hash: "h".into(),
                last_used_at: None,
                clone_suspected_at: None,
                user_handle: None,
            })
            .await
            .unwrap();
        let admins = vec!["amy".to_string(), "bob".to_string()];
        assert_eq!(
            admins_without_passkey(&passkeys, &admins).await.unwrap(),
            vec!["bob".to_string()]
        );
    }
}
