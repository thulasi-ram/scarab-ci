//! Step-up confirmation ports (ADR-0073): passkeys, WebAuthn challenges,
//! StepUpConfirmations (a 5-minute window, or one exact action),
//! StepUpConfirmationRequests (what a machine raises for its human), and the
//! append-only OrgSecurityEventLog.
//!
//! Types and traits only. The verifier lives in `scarab-webauthn`, the policy
//! in the server, and every source of randomness (challenge nonces, ids, a
//! passkey user handle) at the composition root — a store here is handed the
//! random bytes, never asked to make them.
//!
//! Every time is unix-ms, as everywhere else in this crate.

use std::collections::BTreeSet;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{IdentityError, Role};

/// How long a window StepUpConfirmation lasts from the moment it is made
/// (ADR-0073 §4). Fixed at insert, never extended by use.
pub const STEP_UP_WINDOW_MS: i64 = 5 * 60 * 1000;

/// How long a WebAuthn challenge may be answered.
pub const WEBAUTHN_CHALLENGE_TTL_MS: i64 = 2 * 60 * 1000;

/// How long a StepUpConfirmationRequest waits for its human.
pub const STEP_UP_REQUEST_TTL_MS: i64 = 5 * 60 * 1000;

/// How long after a **browser** login a first passkey may be enrolled
/// (ADR-0073 §2).
pub const FRESH_LOGIN_MS: i64 = 5 * 60 * 1000;

/// The most live (pending, unexpired) requests one requester may hold.
pub const MAX_PENDING_STEP_UP_REQUESTS: u64 = 10;

/// The most live (pending, unexpired) requests that may wait for one human,
/// across every credential acting for them — so N tokens cannot park N×10.
pub const MAX_PENDING_STEP_UP_REQUESTS_PER_HUMAN: u64 = 20;

/// The caps [`StepUpStore::raise_request`] enforces, counted atomically with
/// the insert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepUpConfirmationRequestPendingCaps {
    /// Live requests one requester (a token, a Bearer session) may hold.
    pub per_requester: u64,
    /// Live requests one human (`for_human`) may have waiting.
    pub per_human: u64,
}

impl StepUpConfirmationRequestPendingCaps {
    /// [`MAX_PENDING_STEP_UP_REQUESTS`] and
    /// [`MAX_PENDING_STEP_UP_REQUESTS_PER_HUMAN`].
    pub const DEFAULT: StepUpConfirmationRequestPendingCaps =
        StepUpConfirmationRequestPendingCaps {
            per_requester: MAX_PENDING_STEP_UP_REQUESTS,
            per_human: MAX_PENDING_STEP_UP_REQUESTS_PER_HUMAN,
        };
}

/// What [`StepUpStore::raise_request`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepUpConfirmationRequestRaiseOutcome {
    /// Recorded, pending.
    Raised,
    /// Not recorded: the requester already holds `pending` live requests.
    RequesterFull { pending: u64 },
    /// Not recorded: `pending` live requests already wait for the human.
    HumanFull { pending: u64 },
}

/// How the login behind a [`Session`](crate::Session) happened
/// ([`Session::login_kind`](crate::Session::login_kind)). Stored and
/// serialized as the strings `browser`, `api` and `""`; any other stored
/// string reads as [`Unrecorded`](Self::Unrecorded).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "&'static str")]
pub enum LoginKind {
    /// Completed by the browser OAuth callback.
    Browser,
    /// Minted by the API/CLI login exchange. It can never enroll a first
    /// passkey.
    Api,
    /// A session from before logins were recorded (`""`). Never fresh.
    #[default]
    Unrecorded,
}

impl LoginKind {
    /// The string it is stored and serialized as.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Browser => "browser",
            Self::Api => "api",
            Self::Unrecorded => "",
        }
    }

    /// The kind a stored string names; anything unknown is
    /// [`Unrecorded`](Self::Unrecorded).
    pub fn from_stored(s: &str) -> Self {
        match s {
            "browser" => Self::Browser,
            "api" => Self::Api,
            _ => Self::Unrecorded,
        }
    }
}

impl From<String> for LoginKind {
    fn from(s: String) -> Self {
        Self::from_stored(&s)
    }
}

impl From<LoginKind> for &'static str {
    fn from(k: LoginKind) -> Self {
        k.as_str()
    }
}

// ---------------------------------------------------------------------------
// Passkeys
// ---------------------------------------------------------------------------

/// One registered WebAuthn credential of a Principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Passkey {
    /// Opaque row id — safe to show and to put in a URL.
    pub id: String,
    /// The Principal's subject.
    pub principal: String,
    /// The authenticator's credential id (raw bytes). Unique install-wide.
    pub credential_id: Vec<u8>,
    /// The credential public key as the authenticator sent it (COSE_Key).
    pub public_key_cose: Vec<u8>,
    /// The COSE algorithm (-7 ES256, -8 EdDSA, -257 RS256).
    pub alg: i32,
    /// The last signature counter accepted.
    pub sign_count: u32,
    /// The human label chosen at enrollment.
    pub label: String,
    /// The transports the authenticator reported (`internal`, `usb`, ...).
    pub transports: Vec<String>,
    /// The authenticator's AAGUID, when it sent one. Recorded, never trusted:
    /// attestation is not verified.
    pub aaguid: Option<Vec<u8>>,
    /// BE flag at registration: the credential may be synced.
    pub backup_eligible: bool,
    /// BS flag, as last seen.
    pub backup_state: bool,
    pub created_at: i64,
    /// SHA-256 of the session that enrolled it.
    pub created_session_hash: String,
    pub last_used_at: Option<i64>,
    /// Set once a counter went backwards (or the same count was presented
    /// twice). A flagged credential is never offered or accepted again.
    pub clone_suspected_at: Option<i64>,
    /// The WebAuthn user handle the credential was created under, when it is
    /// not its Principal's own: a passkey a merge moved from a folded
    /// Principal (git-bug def16bd). `None`: the Principal's handle.
    #[serde(default)]
    pub user_handle: Option<Vec<u8>>,
}

/// What [`PasskeyStore::record_use`] did with an assertion's counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasskeyUse {
    /// The counter moved forward (or both it and the stored one are 0); the
    /// use is recorded.
    Recorded,
    /// The counter did not move forward, or the credential was already
    /// flagged: it is (now) flagged `clone_suspected_at` and the use refused.
    CloneSuspected,
    /// No such passkey.
    NotFound,
}

/// Durable store of passkeys and each Principal's WebAuthn user handle.
#[async_trait]
pub trait PasskeyStore: Send + Sync {
    /// Every passkey of `principal`, flagged ones included, oldest first.
    async fn list(&self, principal: &str) -> Result<Vec<Passkey>, IdentityError>;

    /// The passkey with this credential id, whoever holds it.
    async fn get_by_credential(
        &self,
        credential_id: &[u8],
    ) -> Result<Option<Passkey>, IdentityError>;

    /// `principal`'s WebAuthn user handle. Minted from `fresh` (32 random
    /// bytes the caller drew) the first time and returned unchanged forever
    /// after; a race between two first calls returns the one that won.
    async fn user_handle(
        &self,
        principal: &str,
        fresh: [u8; 32],
    ) -> Result<[u8; 32], IdentityError>;

    /// Record a new passkey. A credential id already registered (to anyone)
    /// is [`IdentityError::Conflict`].
    async fn insert(&self, passkey: &Passkey) -> Result<(), IdentityError>;

    /// Record an accepted assertion, atomically, only while the passkey is
    /// not flagged. `read_count` is the stored counter the assertion was
    /// verified against. The use is recorded, keeping the higher of the
    /// stored and the new counter, when:
    ///
    /// - the counter moved forward (`stored < new`), or both are 0;
    /// - it lost a race (git-bug 7c6338f): `new > read_count`, so it was
    ///   forward when verified, and a concurrent use moved the stored
    ///   counter on to a different value. Two uses with the same non-zero
    ///   count are not a race (an authenticator never repeats one);
    /// - the passkey is backup-eligible: a synced passkey's devices do not
    ///   share a counter, so a counter that did not move is not a clone.
    ///
    /// Anything else flags it (`clone_suspected_at = now`, kept if already
    /// set) and answers [`PasskeyUse::CloneSuspected`].
    async fn record_use(
        &self,
        id: &str,
        read_count: u32,
        new_count: u32,
        backup_state: bool,
        now_ms: i64,
    ) -> Result<PasskeyUse, IdentityError>;

    /// Flag a passkey as suspected cloned. `false` if no such passkey. The
    /// first flag time stands.
    async fn mark_clone(&self, id: &str, now_ms: i64) -> Result<bool, IdentityError>;

    /// Remove one of `principal`'s passkeys. `false` if it holds no such one.
    /// `record` is written with the removal.
    async fn remove(
        &self,
        principal: &str,
        id: &str,
        record: Option<&ChangeRecord>,
    ) -> Result<bool, IdentityError>;

    /// Remove every passkey of `principal`. Returns how many. `record` is
    /// written with the removal, also when there was none to remove, with the
    /// number as `removed` in its detail.
    async fn remove_all(
        &self,
        principal: &str,
        record: Option<&ChangeRecord>,
    ) -> Result<u64, IdentityError>;

    /// Which of `subjects` hold at least one **usable** (unflagged) passkey.
    async fn principals_with_passkeys(
        &self,
        subjects: &[String],
    ) -> Result<BTreeSet<String>, IdentityError>;
}

// ---------------------------------------------------------------------------
// WebAuthn challenges
// ---------------------------------------------------------------------------

/// What a challenge was minted for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChallengePurpose {
    /// Enroll a passkey.
    Register,
    /// Open a 5-minute window.
    Window,
    /// Confirm one exact action (always-ask).
    Action,
    /// Confirm one StepUpConfirmationRequest.
    Request,
    /// Prove a passkey of the Principal an identity link would fold in
    /// (ADR-0079 §2). Minted for the surviving Principal's session; the
    /// assertion must come from a passkey of the folded one.
    Merge,
}

impl ChallengePurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::Window => "window",
            Self::Action => "action",
            Self::Request => "request",
            Self::Merge => "merge",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "register" => Self::Register,
            "window" => Self::Window,
            "action" => Self::Action,
            "request" => Self::Request,
            "merge" => Self::Merge,
            _ => return None,
        })
    }
}

/// A WebAuthn challenge: single use, bound to `(principal, session_hash,
/// purpose)`, valid for [`WEBAUTHN_CHALLENGE_TTL_MS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebauthnChallenge {
    pub id: String,
    pub principal: String,
    /// SHA-256 of the session the ceremony runs in.
    pub session_hash: String,
    pub purpose: ChallengePurpose,
    /// 32 random bytes. For `Action`/`Request` the challenge actually sent is
    /// derived from this and `action_digest`, so the signature commits to the
    /// action.
    pub nonce: Vec<u8>,
    /// The digest of the action an `Action` / `Request` challenge confirms.
    pub action_digest: Option<Vec<u8>>,
    /// The StepUpConfirmationRequest a `Request` challenge confirms.
    pub request_id: Option<String>,
    /// The label a `Register` challenge will give the new passkey.
    pub label: Option<String>,
    /// The (redacted) summary shown to the human.
    pub summary: Option<serde_json::Value>,
    pub created_at: i64,
    pub expires_at: i64,
    pub consumed_at: Option<i64>,
}

/// Durable store of WebAuthn challenges.
#[async_trait]
pub trait ChallengeStore: Send + Sync {
    /// Record a freshly minted challenge.
    async fn put(&self, challenge: &WebauthnChallenge) -> Result<(), IdentityError>;

    /// Delete every challenge past its expiry (`expires_at <= now`), used or
    /// not (retention: an expired challenge can never be answered). Returns
    /// how many.
    async fn reap_expired(&self, now_ms: i64) -> Result<u64, IdentityError>;

    /// Consume challenge `id`, atomically and at most once: only an
    /// unconsumed, unexpired (`expires_at > now`) challenge minted for
    /// `session_hash` is returned (and marked consumed). Anything else —
    /// unknown, used, expired, another session's — is `None`.
    async fn consume(
        &self,
        id: &str,
        session_hash: &str,
        now_ms: i64,
    ) -> Result<Option<WebauthnChallenge>, IdentityError>;

    /// Read challenge `id` without consuming it: the same filter as
    /// [`consume`](Self::consume) (unconsumed, unexpired, minted for
    /// `session_hash`), and nothing is marked.
    async fn peek(
        &self,
        id: &str,
        session_hash: &str,
        now_ms: i64,
    ) -> Result<Option<WebauthnChallenge>, IdentityError>;
}

// ---------------------------------------------------------------------------
// StepUpConfirmations and StepUpConfirmationRequests
// ---------------------------------------------------------------------------

/// What a StepUpConfirmation is good for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmationKind {
    /// Covers window-mode operations on its session until it expires.
    Window,
    /// Covers exactly one operation whose digest it carries, once.
    Action,
    /// Confirmed one StepUpConfirmationRequest (a record; nothing consumes it).
    Request,
}

impl ConfirmationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Action => "action",
            Self::Request => "request",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "window" => Self::Window,
            "action" => Self::Action,
            "request" => Self::Request,
            _ => return None,
        })
    }
}

/// A StepUpConfirmation (ADR-0073 §4): a passkey assertion a human made in a
/// browser session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepUpConfirmation {
    pub id: String,
    pub principal: String,
    /// SHA-256 of the cookie session it was made in. A window covers only
    /// that session.
    pub session_hash: String,
    pub passkey_id: String,
    pub kind: ConfirmationKind,
    pub action_digest: Option<Vec<u8>>,
    pub request_id: Option<String>,
    pub confirmed_at: i64,
    /// Set once, at insert ([`STEP_UP_WINDOW_MS`] after `confirmed_at`), and
    /// never moved: using a window does not extend it.
    pub expires_at: i64,
    pub consumed_at: Option<i64>,
}

/// Who raised a StepUpConfirmationRequest.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "via")]
pub enum StepUpConfirmationRequester {
    /// An issued API token, by its id.
    ApiToken { id: String },
    /// A session presented as `Bearer`, by the SHA-256 of its id.
    BearerSession { session_hash: String },
}

impl StepUpConfirmationRequester {
    /// The `requested_via` column value.
    pub fn via(&self) -> &'static str {
        match self {
            Self::ApiToken { .. } => "api_token",
            Self::BearerSession { .. } => "bearer_session",
        }
    }
}

/// Where a StepUpConfirmationRequest stands. **Expired** is not a state: it is
/// `Pending` past `expires_at`, computed on read ([`StepUpConfirmationRequest::is_expired`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepUpConfirmationRequestState {
    Pending,
    /// Confirmed; the replay is running.
    Executing,
    Executed,
    Failed,
}

impl StepUpConfirmationRequestState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Executing => "executing",
            Self::Executed => "executed",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => Self::Pending,
            "executing" => Self::Executing,
            "executed" => Self::Executed,
            "failed" => Self::Failed,
            _ => return None,
        })
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Executed | Self::Failed)
    }
}

/// A StepUpConfirmationRequest (ADR-0073 §5): a crown-jewel call a machine
/// (an API token, or a session presented as Bearer) made, parked for the
/// human it acts for to confirm with a passkey.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepUpConfirmationRequest {
    /// 128-bit random, URL-safe.
    pub id: String,
    pub org: Option<String>,
    /// The operation id (`secret.put`).
    pub op: String,
    pub method: String,
    pub path: String,
    pub query: String,
    /// The KEK-sealed request body (and requester session id, for a Bearer
    /// session). `None` once the request is terminal.
    pub sealed: Option<Vec<u8>>,
    pub action_digest: Vec<u8>,
    /// The redacted summary shown to the human.
    pub summary: serde_json::Value,
    /// The human who must confirm.
    pub for_human: String,
    pub requester: StepUpConfirmationRequester,
    /// The role cap a Bearer session's replay is held to.
    pub session_role_cap: Option<Role>,
    pub created_at: i64,
    pub expires_at: i64,
    pub state: StepUpConfirmationRequestState,
    pub confirmed_by: Option<String>,
    pub confirmed_at: Option<i64>,
    pub confirmation_id: Option<String>,
    pub executed_at: Option<i64>,
    pub result_status: Option<i32>,
    pub result_summary: Option<String>,
}

impl StepUpConfirmationRequest {
    /// Pending, and past its expiry: nobody may confirm it any more.
    pub fn is_expired(&self, now_ms: i64) -> bool {
        self.state == StepUpConfirmationRequestState::Pending && self.expires_at <= now_ms
    }

    /// The state as shown: `expired` for a pending request past its expiry.
    pub fn state_label(&self, now_ms: i64) -> &'static str {
        if self.is_expired(now_ms) {
            "expired"
        } else {
            self.state.as_str()
        }
    }
}

/// What [`StepUpStore::begin_execution`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepUpConfirmationRequestBeginOutcome {
    /// This caller moved it pending → executing; it alone replays it.
    Begun(Box<StepUpConfirmationRequest>),
    /// No such request.
    NotFound,
    /// Pending, but past its expiry.
    Expired,
    /// Already executing or terminal (someone else confirmed it).
    NotPending(StepUpConfirmationRequestState),
}

/// Durable store of StepUpConfirmations and StepUpConfirmationRequests.
#[async_trait]
pub trait StepUpStore: Send + Sync {
    /// Record a confirmation. Insert only: `expires_at` is never updated.
    async fn put_confirmation(
        &self,
        confirmation: &StepUpConfirmation,
    ) -> Result<(), IdentityError>;

    /// The confirmation `id`, whatever its kind or state. `None` if there
    /// is none (never stored, revoked or reaped). The server reads the
    /// passkey that signed a standing confirmation from it.
    async fn get_confirmation(&self, id: &str)
        -> Result<Option<StepUpConfirmation>, IdentityError>;

    /// Whether `principal` holds a live window confirmation made in session
    /// `session_hash` (`expires_at > now`).
    async fn has_window(
        &self,
        session_hash: &str,
        principal: &str,
        now_ms: i64,
    ) -> Result<bool, IdentityError>;

    /// When the latest live window of `principal` in `session_hash` ends.
    async fn window_expiry(
        &self,
        session_hash: &str,
        principal: &str,
        now_ms: i64,
    ) -> Result<Option<i64>, IdentityError>;

    /// The latest live window of `principal` in `session_hash`, as
    /// `(confirmation id, expires_at)` — what a window-satisfied operation is
    /// recorded as authorised by.
    async fn live_window(
        &self,
        session_hash: &str,
        principal: &str,
        now_ms: i64,
    ) -> Result<Option<(String, i64)>, IdentityError>;

    /// Consume one live, unconsumed action confirmation of `principal` in
    /// `session_hash` for exactly `digest`, atomically and at most once.
    /// Returns the consumed confirmation's id. A window never satisfies this.
    async fn consume_action(
        &self,
        session_hash: &str,
        principal: &str,
        digest: &[u8],
        now_ms: i64,
    ) -> Result<Option<String>, IdentityError>;

    /// Delete every unconsumed action confirmation of `principal` in
    /// `session_hash` for exactly `digest`, except the one with id `keep`.
    /// Returns how many. Called after `keep` is stored, so of two
    /// confirmations stored at once at most one is left (possibly none);
    /// never two.
    async fn delete_other_actions(
        &self,
        session_hash: &str,
        principal: &str,
        digest: &[u8],
        keep: &str,
    ) -> Result<u64, IdentityError>;

    /// Delete `principal`'s standing step-up authority — every window and
    /// every unconsumed action confirmation, in every session (a passkey
    /// reset). Returns how many.
    async fn delete_standing_confirmations_for(
        &self,
        principal: &str,
    ) -> Result<u64, IdentityError>;

    /// Delete the standing step-up authority made with passkey `passkey_id`
    /// — every window and every unconsumed action confirmation it signed,
    /// in every session (the passkey was removed, or flagged as a suspected
    /// clone). Returns how many.
    async fn delete_standing_confirmations_for_passkey(
        &self,
        passkey_id: &str,
    ) -> Result<u64, IdentityError>;

    /// Record a new request (state `Pending`) only if its requester holds
    /// fewer than `caps.per_requester` and its human (`for_human`) fewer than
    /// `caps.per_human` live (pending, unexpired at `now_ms`) requests —
    /// counted and inserted **atomically**: concurrent raises for one human
    /// can never together exceed the caps.
    async fn raise_request(
        &self,
        request: &StepUpConfirmationRequest,
        caps: StepUpConfirmationRequestPendingCaps,
        now_ms: i64,
    ) -> Result<StepUpConfirmationRequestRaiseOutcome, IdentityError>;

    async fn get_request(
        &self,
        id: &str,
    ) -> Result<Option<StepUpConfirmationRequest>, IdentityError>;

    /// Move request `id` pending → executing, atomically and only if it has
    /// not expired, stamping who confirmed it. Exactly one of any number of
    /// concurrent callers gets [`StepUpConfirmationRequestBeginOutcome::Begun`].
    async fn begin_execution(
        &self,
        id: &str,
        confirmed_by: &str,
        confirmation_id: &str,
        now_ms: i64,
    ) -> Result<StepUpConfirmationRequestBeginOutcome, IdentityError>;

    /// Settle an executing request as `state` (`Executed` or `Failed`),
    /// recording the result and **clearing the sealed body**. `false` if it
    /// was not executing. A non-terminal `state` is refused.
    async fn finish_request(
        &self,
        id: &str,
        state: StepUpConfirmationRequestState,
        result_status: Option<i32>,
        result_summary: Option<&str>,
        now_ms: i64,
    ) -> Result<bool, IdentityError>;

    /// The requests still `executing` that were confirmed at or before
    /// `confirmed_at_or_before_ms`, oldest first, at most `limit`: the
    /// replay of each began and nothing settled it (the handler was dropped,
    /// or the server stopped). The caller settles them with
    /// [`finish_request`](Self::finish_request).
    async fn requests_left_executing(
        &self,
        confirmed_at_or_before_ms: i64,
        limit: u32,
    ) -> Result<Vec<StepUpConfirmationRequest>, IdentityError>;

    /// How many live (pending, unexpired) requests `requester` holds.
    async fn pending_count(
        &self,
        requester: &StepUpConfirmationRequester,
        now_ms: i64,
    ) -> Result<u64, IdentityError>;

    /// How many live (pending, unexpired) requests target Org `org`.
    async fn pending_in_org(&self, org: &str, now_ms: i64) -> Result<u64, IdentityError>;

    /// Retention (never the event log, which is the evidence):
    /// - delete every confirmation past its expiry (`expires_at <= now`);
    /// - clear the sealed body of every expired pending request, and of
    ///   every request still `executing` [`STEP_UP_REQUEST_TTL_MS`] after it
    ///   was confirmed (its replay opened the body long ago; a crash left it)
    ///   — the body (a secret value, perhaps) is never kept past its use;
    /// - delete every request that settled (executed / failed), expired, or
    ///   was left executing, before `older_than_ms`.
    ///
    /// Returns how many rows were deleted.
    async fn reap(&self, now_ms: i64, older_than_ms: i64) -> Result<u64, IdentityError>;
}

// ---------------------------------------------------------------------------
// OrgSecurityEventLog
// ---------------------------------------------------------------------------

/// The event kinds the step-up build writes. `kind` stays a string on
/// [`SecurityEvent`] so a row written by a newer binary still reads.
pub mod security_event_kind {
    /// Makes a constant of each kind, and the list of them all: whatever
    /// decides something for each kind can then be asked about every one.
    macro_rules! kinds {
        ($($(#[$doc:meta])* $name:ident = $kind:literal;)*) => {
            $($(#[$doc])* pub const $name: &str = $kind;)*

            pub const ALL: &[&str] = &[$($name),*];
        };
    }

    kinds! {
        STEP_UP_CONFIRMED = "step_up.confirmed";
        STEP_UP_REFUSED = "step_up.refused";
        OP_AUTHORISED = "op.authorised";
        /// An operation of the route catalog was done: `op` says which, and the
        /// target what it was done to. Written by the guard once the handler has
        /// answered, or by the operation's store with the change itself
        /// ([`ChangeRecord`](super::ChangeRecord)). The detail holds the answer's
        /// `status` only when the guard wrote it.
        OP_COMPLETED = "op.completed";
        REQUEST_RAISED = "request.raised";
        REQUEST_CONFIRMED = "request.confirmed";
        REQUEST_EXECUTED = "request.executed";
        REQUEST_FAILED = "request.failed";
        PASSKEY_ENROLLED = "passkey.enrolled";
        PASSKEY_REMOVED = "passkey.removed";
        PASSKEY_RESET = "passkey.reset";
        PASSKEY_BREAK_GLASS_RESET = "passkey.break_glass_reset";
        PASSKEY_CLONE_SUSPECTED = "passkey.clone_suspected";
        /// A backup-eligible (synced) passkey presented a counter that did not
        /// move forward: recorded, not flagged.
        PASSKEY_COUNTER_REGRESSED = "passkey.counter_regressed";
        /// An identity link folded another Principal into this one and moved
        /// one of its passkeys here (git-bug def16bd). No longer written: a
        /// merge deletes the folded Principal's passkeys (ADR-0079 §3). Kept so
        /// older events still read.
        PASSKEY_MOVED_ON_MERGE = "passkey.moved_on_merge";
        /// An identity link folded another Principal into this one and deleted
        /// one of its passkeys (ADR-0079 §3). One per passkey; the detail names
        /// both Principals.
        PASSKEY_REMOVED_ON_MERGE = "passkey.removed_on_merge";
        GUARD_NOT_CONSULTED = "guard.not_consulted";
        /// `scarab-server admin grant`: an operator seeded a role binding
        /// straight in the database.
        BINDING_OPERATOR_GRANT = "binding.operator_grant";
        /// An org Admin compared pasted text with the org's stored secret
        /// values and connection credentials. The detail names what matched
        /// (key and scope, or connection), never the text or a value. Also what
        /// the org's hourly and daily limits count.
        SECRET_MATCH_CHECKED = "secret.match_checked";
        /// An org Owner changed the org's leak check limits. The detail holds
        /// the old and the new `per_hour` and `per_day`.
        SECRET_MATCH_LIMITS_CHANGED = "secret.match_limits_changed";
        /// An org admin changed the org's Fork Run approval setting (ADR-0086
        /// §9). The detail holds the old and the new setting (`off`,
        /// `agent_started` or `all`).
        FORK_RUN_APPROVAL_CHANGED = "fork_run_approval.changed";
        /// An org admin turned the org's OAuth loopback-redirect switch on or
        /// off. The detail holds the old and the new value (`allowed`) and how
        /// many grants turning it off revoked (`grants_revoked`).
        OAUTH_LOOPBACK_REDIRECTS_CHANGED = "oauth.loopback_redirects.changed";
        /// The forge said a person left the org (flow audit 0.14.0 M9), and the
        /// server deleted one role binding a forge import had seeded for them.
        /// The target is the binding's scope; the detail holds its role.
        LEFT_ORG_BINDING_REMOVED = "left_org.binding_removed";
        /// The server removed a person who left the org from one approver list
        /// of an Environment: its baseline, or one Project's overlay (the
        /// detail's `project`). The target is the Environment.
        LEFT_ORG_APPROVER_REMOVED = "left_org.approver_removed";
        /// The server did not remove a person who left the org from an approver
        /// list because they are its only approver: an Environment with no
        /// approvers lets anyone with write approve. An admin decides.
        LEFT_ORG_APPROVER_KEPT = "left_org.approver_kept";
        /// The server revoked an issued API token, scoped to the org, of a
        /// person who left it. The target is the token's id.
        LEFT_ORG_TOKEN_REVOKED = "left_org.token_revoked";
        /// The server removed a person who left the org from one of its member
        /// groups. The target is the group's name; the detail holds its id.
        LEFT_ORG_GROUP_MEMBER_REMOVED = "left_org.group_member_removed";
        /// The server ended the grant that let a person who left the org change
        /// an Environment's protection rules. The target is the Environment.
        LEFT_ORG_ENVIRONMENT_MAINTAINER_REMOVED = "left_org.environment_maintainer_removed";
        /// An install-wide Owner removed the person's access to every org
        /// (ADR-0111 §3), and with it the roles and API tokens they had in this
        /// one. The detail holds how many of each.
        LEFT_ORG_ACCESS_REMOVED = "left_org.access_removed";
        /// An Org's last forge connection was removed or given to another Org,
        /// so nobody checks any more who is in its forge account, and a role
        /// the forge gave there ended (ADR-0111 §7). Not `left_org.`: the
        /// person did not leave. The target is the role's scope; the detail
        /// holds the role, the login provider, the connection and who removed
        /// it.
        FORGE_ROLE_ENDED = "forge_role.ended";
        /// The same, for an admin of the Org whose role from the forge stays
        /// because nobody else was made an admin of it.
        FORGE_ROLE_KEPT = "forge_role.kept";
        /// An install-wide Owner removed a person's access to the whole
        /// install. The target is the person's id; the detail counts what ended.
        PERSON_REMOVED = "person.removed";
        /// The person may sign in again: an Owner restored them, or they were
        /// put on the owners list (caller `server:owners_list`). They hold
        /// nothing until somebody gives them a role.
        PERSON_RESTORED = "person.restored";
        /// An Admin had files of an ended Run deleted before their period was over.
        /// The target is the Run; the detail holds the reason and the kinds of files.
        /// Nobody reads them from then on.
        RUN_FILES_DELETION_REQUESTED = "run.files.deletion_requested";
        /// The bytes of all of them are deleted (caller `server:retention`).
        RUN_FILES_DELETION_FINISHED = "run.files.deletion_finished";
        /// `scarab-server admin end-access`: an operator ended the sessions and
        /// tokens of everybody, or one kind of them, as after a restore. The
        /// detail holds which, how many, the host, the OS user and the reason.
        ACCESS_OPERATOR_ENDED = "access.operator_ended";
        /// Someone read or exported who has access: to an org, or without one to
        /// the whole install. The detail holds the format and how many rows.
        ACCESS_REVIEW_READ = "access_review.read";
        /// Someone exported what every repository of the org sets differently
        /// from it, as CSV. The detail holds the repository it was narrowed to.
        REPOSITORY_DIFFERENCES_READ = "repository_differences.read";
        /// An org admin created, renamed or deleted a member group (ADR-0098).
        /// The target is its name; the detail holds its id, and for a rename the
        /// old name.
        MEMBER_GROUP_CREATED = "member_group.created";
        MEMBER_GROUP_RENAMED = "member_group.renamed";
        MEMBER_GROUP_DELETED = "member_group.deleted";
        /// An org admin added people to a member group. The target is the group's
        /// name; the detail holds its id and each person's name and id.
        MEMBER_GROUP_MEMBER_ADDED = "member_group.member_added";
        /// An org admin removed a person from a member group; the detail names them.
        MEMBER_GROUP_MEMBER_REMOVED = "member_group.member_removed";
        /// An org admin made a person a maintainer of an Environment (ADR-0103).
        /// The target is the Environment; the detail names the person.
        ENVIRONMENT_MAINTAINER_GRANTED = "environment_maintainer.granted";
        /// Someone who maintains an Environment linked two accounts, and the grant
        /// is now the remaining account's. The target is the Environment; the
        /// detail names that account and the one it came `from`.
        ENVIRONMENT_MAINTAINER_MOVED = "environment_maintainer.moved";
        /// A person stopped being a maintainer of an Environment. The target is
        /// the Environment; the detail names the person, and holds a `reason`
        /// when no admin revoked the grant itself: `org_role_removed`,
        /// `accounts_linked` or `chart_took_over`.
        ENVIRONMENT_MAINTAINER_REVOKED = "environment_maintainer.revoked";
        /// A maintainer changed an Environment's protection rules. The target is
        /// the Environment; the detail holds the rules before and after.
        ENVIRONMENT_MAINTAINER_RULES_CHANGED = "environment_maintainer.rules_changed";
        /// An org admin named a team of the org's forge account as a group
        /// approvers may name. The target is its path; the detail holds its id
        /// and its members' logins.
        FORGE_GROUP_ADDED = "forge_group.added";
        /// The server read a forge group's members and they had changed. The
        /// target is its path; the detail holds the logins that came and went.
        FORGE_GROUP_MEMBERS_CHANGED = "forge_group.members_changed";
        /// An org admin (after a passkey step-up) or an operator
        /// (`scarab-server admin repair apply`) repaired a Diagnosis (git-bug
        /// 38f1443): for a repository created again on the forge, the new
        /// repository took over the Project. The target is the Project and both
        /// ids; the detail holds the Diagnosis's id and facts, and for an
        /// operator the host, OS user and reason.
        REPAIR_APPLIED = "repair.applied";
        /// A Repair of a move an org admin or an operator asked for was refused
        /// while it was checked again (git-bug ea2fa30): the Project, the
        /// connections or the forge no longer matched (a Project or connections
        /// changed closes the move), the webhook could not be put, the move was
        /// closed already, or it was blocked. The target is the
        /// Project; the detail holds the Diagnosis's id, the reason, and for a
        /// move to a Forgejo connection whether the new connection's webhook was
        /// put on the repository and removed again.
        REPAIR_REFUSED = "repair.refused";
        /// An org admin asked for a Project's move to another connection and the
        /// forge confirmed it (git-bug ea2fa30): an open Diagnosis records it.
        /// The target is the Project and both connections; the detail holds the
        /// Diagnosis's id, whether it is new or was open already, and the id of
        /// the open move it replaced, if any.
        MOVE_REQUESTED = "diagnosis.move_requested";

        /// An org admin pointed a readable address at a Plugin's endpoint, or
        /// stopped using it (ADR-0102). The target is the address; the detail
        /// names the installation and endpoint, those it pointed at before a
        /// move, and how many grants were revoked with it.
        PLUGIN_ADDRESS_SET = "plugin_address.set";
        PLUGIN_ADDRESS_STOPPED = "plugin_address.stopped";

        /// The server's start wrote an Environment or a Policy that the Helm
        /// chart owns (ADR-0101 §6). The caller is `server:chart`; the detail
        /// holds the old and new settings, the chart's version and the hash of
        /// the values.
        CHART_ITEM_APPLIED = "chart_item.applied";
        /// The chart took over an Environment or a Policy that was edited in
        /// the UI.
        CHART_ITEM_TAKEN_OVER = "chart_item.taken_over";
        /// The chart's values no longer hold an item it owned: the item keeps
        /// its settings, and the UI edits it again.
        CHART_ITEM_RELEASED = "chart_item.released";
        /// An org admin said who a person the chart names is, with a passkey
        /// (ADR-0101 §4). The detail holds the name and the person's id.
        CHART_APPROVER_CONFIRMED = "chart_item.approver_confirmed";
    }

    /// What every event about a person who left an org starts with: each one
    /// says that they left, and when.
    pub const LEFT_ORG_PREFIX: &str = "left_org.";

    /// The Org-less kinds an Org's log shows about its members: the human's
    /// own confirmations and passkey lifecycle. Org-less operations,
    /// refusals and requests (identity links, passkey adds, forge
    /// connections) belong to no Org and stay out of every Org's view.
    pub const ORG_VISIBLE_ORGLESS: &[&str] = &[
        STEP_UP_CONFIRMED,
        PASSKEY_ENROLLED,
        PASSKEY_REMOVED,
        PASSKEY_RESET,
        PASSKEY_BREAK_GLASS_RESET,
        PASSKEY_CLONE_SUSPECTED,
        PASSKEY_COUNTER_REGRESSED,
        PASSKEY_MOVED_ON_MERGE,
        PASSKEY_REMOVED_ON_MERGE,
    ];
}

/// One row of the append-only OrgSecurityEventLog (ADR-0073 §7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityEvent {
    /// Assigned by the log on append (ignored on input); orders the log.
    pub seq: i64,
    pub id: String,
    /// `None` = not bound to one Org (passkeys, confirmations, install-wide
    /// ForgeConnection operations). An Org's admins still see such an event
    /// about one of their members.
    pub org: Option<String>,
    pub at: i64,
    pub kind: String,
    /// The human/principal the event is about.
    pub subject: String,
    /// `session:cookie`, `session:bearer`, `api_token:<id>`,
    /// `agent_token:<id>`, `service_account_token:<id>`,
    /// `operator:break-glass` or `operator:end-access`.
    pub caller: String,
    pub op: Option<String>,
    pub target: Option<String>,
    pub confirmation_id: Option<String>,
    pub request_id: Option<String>,
    pub passkey_id: Option<String>,
    pub session_hash: Option<String>,
    pub detail: serde_json::Value,
}

impl SecurityEvent {
    /// What the server's own log says of an event the OrgSecurityEventLog did
    /// not take, as JSON: who, what, on what, in which Org and the HTTP
    /// status. The detail is left out, as it may hold what a person typed,
    /// and so is an email address in the target (a role binding names one).
    pub fn for_server_log(&self) -> String {
        let target = self.target.as_deref().map(|target| {
            let parts: Vec<&str> = target
                .split('/')
                .map(|part| if has_address(part) { "<address>" } else { part })
                .collect();
            parts.join("/")
        });
        serde_json::json!({
            "kind": self.kind,
            "op": self.op,
            "target": target,
            "org": self.org,
            "subject": self.subject,
            "caller": self.caller,
            "status": self.detail.get("status"),
        })
        .to_string()
    }
}

/// Does `part` of a target hold an email address: an `@` with a domain after
/// it? A library source pinned to a commit has an `@` and no domain.
fn has_address(part: &str) -> bool {
    part.rsplit_once('@')
        .is_some_and(|(_, domain)| domain.contains('.'))
}

/// The event a store appends with a change, in the change's own transaction:
/// a change that did not happen (a second revoke, a name that is not there)
/// leaves no event. The store fills in what only it knows
/// ([`noting`](Self::noting)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRecord {
    pub event: SecurityEvent,
    /// Whether the change stands when the log does not take the event.
    pub when_unrecorded: WhenUnrecorded,
}

/// What a store does with a change whose event the log does not take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhenUnrecorded {
    /// The change stands, and the failure is logged. For what stops something
    /// (a kill, a suspend, a revoke): it must work when the log does not.
    KeepChange,
    /// Nothing is written, and the store's call fails.
    RefuseChange,
}

impl ChangeRecord {
    /// A change that takes effect with or without its event.
    pub fn best_effort(event: SecurityEvent) -> Self {
        Self {
            event,
            when_unrecorded: WhenUnrecorded::KeepChange,
        }
    }

    /// A change that is not made unless its event is.
    pub fn required(event: SecurityEvent) -> Self {
        Self {
            event,
            when_unrecorded: WhenUnrecorded::RefuseChange,
        }
    }

    /// This record with `value` under `key` in the event's detail.
    pub fn noting(&self, key: &str, value: serde_json::Value) -> Self {
        let mut noted = self.clone();
        match noted.event.detail.as_object_mut() {
            Some(detail) => {
                detail.insert(key.to_string(), value);
            }
            None => noted.event.detail = serde_json::json!({ key: value }),
        }
        noted
    }
}

/// Which events [`OrgSecurityEventLog::list`] returns, newest first.
///
/// - `org: Some(o)` — the **Org log**: events of `o`, plus Org-less events
///   about anyone who holds a live binding in `o` (read at query time).
/// - `subject: Some(s)` — only events about `s` (the **own log**, alone).
/// - both `None` — every event (**install-wide**).
///
/// The two compose with AND; `kinds` (empty = any), the time range,
/// `target_contains` and `before_seq` narrow further.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecurityEventFilter {
    pub org: Option<String>,
    pub subject: Option<String>,
    /// Other names of `subject`'s Principal: rows written before ADR-0080
    /// name it by handle, rows after by id. Matched only with `subject`.
    pub subject_aliases: Vec<String>,
    pub kinds: Vec<String>,
    /// Only events with `at >= from_at` (unix ms).
    pub from_at: Option<i64>,
    /// Only events with `at < to_at` (unix ms).
    pub to_at: Option<i64>,
    /// Only events whose `target` contains this text, ignoring case. In an
    /// Org view (`org: Some`) it matches only events bound to an Org: an
    /// Org-less event's target can be redacted in that view, and a filter
    /// on it would reveal what the redaction hides.
    pub target_contains: Option<String>,
    /// Only events with `seq < before_seq` (keyset pagination).
    pub before_seq: Option<i64>,
    /// At most this many; 0 is treated as 1.
    pub limit: u32,
}

/// The append-only OrgSecurityEventLog. There is no update and no delete.
#[async_trait]
pub trait OrgSecurityEventLog: Send + Sync {
    /// Append `event`; returns its assigned `seq`. A log that is locked
    /// fails it within seconds: the caller holds a connection meanwhile.
    async fn append(&self, event: &SecurityEvent) -> Result<i64, IdentityError>;

    async fn list(&self, filter: &SecurityEventFilter)
        -> Result<Vec<SecurityEvent>, IdentityError>;

    /// When the log last recorded that each of `principals` (ids) left `org`
    /// (unix ms): their latest [`LEFT_ORG_PREFIX`] event there. Someone with
    /// none is left out.
    ///
    /// [`LEFT_ORG_PREFIX`]: security_event_kind::LEFT_ORG_PREFIX
    async fn last_left(
        &self,
        org: &str,
        principals: &[String],
    ) -> Result<std::collections::HashMap<String, i64>, IdentityError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: the server's log holding an email address, or a detail; a
    /// pinned library source hidden as if it were one.
    #[test]
    fn a_lost_event_is_logged_without_an_address_or_its_detail() {
        let event = |target: &str| SecurityEvent {
            seq: 0,
            id: "e1".into(),
            org: Some("acme".into()),
            at: 1,
            kind: security_event_kind::OP_COMPLETED.into(),
            subject: "p-1".into(),
            caller: "session:cookie".into(),
            op: Some("binding.put".into()),
            target: Some(target.into()),
            confirmation_id: None,
            request_id: None,
            passkey_id: None,
            session_hash: None,
            detail: serde_json::json!({ "status": 204, "note": "typed text" }),
        };
        let line = event("acme/oidc:amy@example.com").for_server_log();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            serde_json::json!({
                "kind": "op.completed", "op": "binding.put", "target": "acme/<address>",
                "org": "acme", "subject": "p-1", "caller": "session:cookie", "status": 204,
            })
        );
        let source = "acme/github.com/acme/lib/build.yaml@0a1b2c";
        assert!(event(source).for_server_log().contains(source));
    }

    #[test]
    fn enum_wire_names_round_trip() {
        for p in [
            ChallengePurpose::Register,
            ChallengePurpose::Window,
            ChallengePurpose::Action,
            ChallengePurpose::Request,
            ChallengePurpose::Merge,
        ] {
            assert_eq!(ChallengePurpose::parse(p.as_str()), Some(p));
        }
        assert_eq!(ChallengePurpose::parse("Window"), None, "names are exact");
        assert_eq!(
            ConfirmationKind::parse("merge"),
            None,
            "a merge confirms no kind"
        );
        for k in [
            ConfirmationKind::Window,
            ConfirmationKind::Action,
            ConfirmationKind::Request,
        ] {
            assert_eq!(ConfirmationKind::parse(k.as_str()), Some(k));
        }
        for s in [
            StepUpConfirmationRequestState::Pending,
            StepUpConfirmationRequestState::Executing,
            StepUpConfirmationRequestState::Executed,
            StepUpConfirmationRequestState::Failed,
        ] {
            assert_eq!(StepUpConfirmationRequestState::parse(s.as_str()), Some(s));
        }
        assert_eq!(
            StepUpConfirmationRequestState::parse("expired"),
            None,
            "expired is computed"
        );
    }

    #[test]
    fn a_request_is_expired_only_while_pending_and_past_expiry() {
        let mut r = StepUpConfirmationRequest {
            id: "r".into(),
            org: None,
            op: "secret.put".into(),
            method: "POST".into(),
            path: "/v1/secrets".into(),
            query: String::new(),
            sealed: None,
            action_digest: vec![0; 32],
            summary: serde_json::json!({}),
            for_human: "amy".into(),
            requester: StepUpConfirmationRequester::ApiToken { id: "t".into() },
            session_role_cap: None,
            created_at: 0,
            expires_at: 1_000,
            state: StepUpConfirmationRequestState::Pending,
            confirmed_by: None,
            confirmed_at: None,
            confirmation_id: None,
            executed_at: None,
            result_status: None,
            result_summary: None,
        };
        assert!(!r.is_expired(999));
        assert!(r.is_expired(1_000), "expiry is exclusive at the instant");
        assert_eq!(r.state_label(1_000), "expired");
        r.state = StepUpConfirmationRequestState::Executed;
        assert!(!r.is_expired(5_000), "a settled request never expires");
        assert_eq!(r.state_label(5_000), "executed");
    }
}
