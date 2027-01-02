//! The log of sign-ins and sign-outs: who, when, through which login
//! provider, and the ones that were refused. A row belongs to no Org.
//!
//! [`SessionStore`](crate::SessionStore) writes the row of a session that
//! starts or ends, with the session. A refused sign-in has no session and
//! names no person: the server counts it and appends it through
//! [`SignInLog`].

use async_trait::async_trait;

use crate::{session_id_hash, IdentityError, LoginKind, Session};

/// What a [`SignInRecord`] row says happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInKind {
    SignedIn,
    SignedOut,
    Refused,
    /// Somebody ended the session from outside it: an administrator, or the
    /// person from another of their sessions.
    Ended,
}

impl SignInKind {
    pub const ALL: [SignInKind; 4] = [Self::SignedIn, Self::SignedOut, Self::Refused, Self::Ended];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SignedIn => "signed_in",
            Self::SignedOut => "signed_out",
            Self::Refused => "refused",
            Self::Ended => "ended",
        }
    }

    /// The kind a request names, or `None` for any other text.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == text)
    }
}

/// Why a sign-in was refused: the server's own words, never the provider's
/// text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignInRefusal {
    /// The provider sent the person back with an error and no code: they
    /// pressed Cancel, or the provider does not let them in.
    ProviderDenied,
    /// The browser came back without the cookie the login set: it expired,
    /// is blocked, or another browser started the login.
    NoLoginStarted,
    /// The `state` is not the one this browser's login started with.
    StateMismatch,
    /// The provider only links accounts; nobody signs in with it.
    LinkOnlyProvider,
    /// The provider refused the code, or what it says of the person does not
    /// verify.
    CodeRefused,
    /// The provider could not be reached, its answer could not be read, or
    /// Scarab could not look the person up. The server's own log has the
    /// error.
    ProviderFailed,
    /// An install-wide Owner removed the person's access.
    AccessRemoved,
}

impl SignInRefusal {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ProviderDenied => "provider_denied",
            Self::NoLoginStarted => "no_login_started",
            Self::StateMismatch => "state_mismatch",
            Self::LinkOnlyProvider => "link_only_provider",
            Self::CodeRefused => "code_refused",
            Self::ProviderFailed => "provider_failed",
            Self::AccessRemoved => "access_removed",
        }
    }

    /// The reason a failed exchange is recorded with.
    pub fn of(error: &IdentityError) -> Self {
        match error {
            IdentityError::LinkOnly(_) => Self::LinkOnlyProvider,
            IdentityError::Issuance(_) | IdentityError::Busy => Self::ProviderFailed,
            IdentityError::AccessRemoved => Self::AccessRemoved,
            _ => Self::CodeRefused,
        }
    }
}

/// One row of the log. The words are text, so a server reads a row that a
/// newer one wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInRecord {
    /// Its place in the log; `0` until it is stored.
    pub seq: i64,
    /// Unix ms. Of the last one, in a row that counts several.
    pub at: i64,
    /// A [`SignInKind`].
    pub kind: String,
    /// The Principal's id; `None` when refused, since nobody is known then.
    pub principal_id: Option<String>,
    /// The configured login provider's id. `None` without one, and on a
    /// session's end: its sign-in has it, under the same `session_hash`.
    pub provider: Option<String>,
    /// A [`LoginKind`]; `None` for a session from before it was recorded.
    pub login_kind: Option<String>,
    /// A [`SignInRefusal`], when refused.
    pub reason: Option<String>,
    /// How many sign-ins the row stands for: 1, or more for refusals that
    /// were counted together.
    pub count: i32,
    /// [`session_id_hash`] of the session, as the security event log holds
    /// it. `None` when refused.
    pub session_hash: Option<String>,
    /// The id of the Principal who ended it; only in a [`SignInKind::Ended`].
    pub ended_by: Option<String>,
    /// The address it came from ([`SignInVia`]), in a row about one sign-in.
    pub client_address: Option<String>,
}

/// How somebody signs in, as far as the log keeps it.
#[derive(Debug, Clone, Copy, Default)]
pub struct SignInVia<'a> {
    /// The configured login provider's id. `None` without one.
    pub provider: Option<&'a str>,
    /// The client's address, where the operator asked to keep it.
    pub client_address: Option<&'a str>,
}

/// `kind` as a row holds it.
fn stored_login_kind(kind: LoginKind) -> Option<String> {
    Some(kind.as_str().to_string()).filter(|k| !k.is_empty())
}

impl SignInRecord {
    /// `session` has started.
    pub fn signed_in(session: &Session, via: SignInVia<'_>) -> Self {
        Self {
            seq: 0,
            at: session.created_at,
            kind: SignInKind::SignedIn.as_str().to_string(),
            principal_id: Some(session.principal.subject.clone()),
            provider: via.provider.map(str::to_string),
            login_kind: stored_login_kind(session.login_kind),
            reason: None,
            count: 1,
            session_hash: Some(session_id_hash(&session.id)),
            ended_by: None,
            client_address: via.client_address.map(str::to_string),
        }
    }

    /// The session `id` of `principal_id` was ended at `at`.
    pub fn signed_out(
        id: &str,
        principal_id: Option<String>,
        login_kind: LoginKind,
        at: i64,
    ) -> Self {
        Self {
            seq: 0,
            at,
            kind: SignInKind::SignedOut.as_str().to_string(),
            principal_id,
            provider: None,
            login_kind: stored_login_kind(login_kind),
            reason: None,
            count: 1,
            session_hash: Some(session_id_hash(id)),
            ended_by: None,
            client_address: None,
        }
    }

    /// `ended_by` ended the session of `principal_id` whose id hashes to
    /// `session_hash`, at `at`.
    pub fn ended(
        session_hash: &str,
        principal_id: &str,
        login_kind: LoginKind,
        ended_by: &str,
        at: i64,
    ) -> Self {
        Self {
            seq: 0,
            at,
            kind: SignInKind::Ended.as_str().to_string(),
            principal_id: Some(principal_id.to_string()),
            provider: None,
            login_kind: stored_login_kind(login_kind),
            reason: None,
            count: 1,
            session_hash: Some(session_hash.to_string()),
            ended_by: Some(ended_by.to_string()),
            client_address: None,
        }
    }

    /// `count` sign-ins were refused for `reason`, the last at `at`.
    pub fn refused(
        reason: SignInRefusal,
        provider: Option<&str>,
        login_kind: LoginKind,
        count: i32,
        at: i64,
    ) -> Self {
        Self {
            seq: 0,
            at,
            kind: SignInKind::Refused.as_str().to_string(),
            principal_id: None,
            provider: provider.map(str::to_string),
            login_kind: stored_login_kind(login_kind),
            reason: Some(reason.as_str().to_string()),
            count,
            session_hash: None,
            ended_by: None,
            client_address: None,
        }
    }
}

/// Which rows [`SignInLog::list_sign_ins`] answers. Every field narrows.
#[derive(Debug, Clone, Default)]
pub struct SignInFilter {
    /// Only rows about one of these Principals. Empty: everyone's, and the
    /// refused ones.
    pub principals: Vec<String>,
    pub kind: Option<SignInKind>,
    /// Only rows with `seq` below this.
    pub before_seq: Option<i64>,
    pub limit: u32,
}

/// The log as its reader, the refusal counter and the retention sweep use it.
#[async_trait]
pub trait SignInLog: Send + Sync {
    /// Append a refused sign-in. Waits at most two seconds for a lock.
    async fn append_refused(&self, row: &SignInRecord) -> Result<(), IdentityError>;
    /// Rows, newest first.
    async fn list_sign_ins(
        &self,
        filter: &SignInFilter,
    ) -> Result<Vec<SignInRecord>, IdentityError>;
    /// Delete rows from before `cutoff_ms` (unix ms) among the `limit` oldest;
    /// how many. Fewer than `limit` means none are left. Waits at most two
    /// seconds for a lock.
    async fn delete_sign_ins_before(
        &self,
        cutoff_ms: i64,
        limit: u32,
    ) -> Result<u64, IdentityError>;
}
