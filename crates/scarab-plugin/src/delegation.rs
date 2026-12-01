//! DelegatedCallerHandles and their journal (ADR-0086 §3, §4): the port
//! PluginApi stores them through.
//!
//! A Plugin never holds a caller's credential. With each request core
//! forwards to it, core gives it a handle: an opaque value with which it
//! calls core as that caller, through PluginApi on the broker listener. The
//! handle's authority is the intersection of the caller's PrincipalToken,
//! the endpoint operation's `may`, and its own counters. It is a row, so any
//! server replica can honour it.

use async_trait::async_trait;

use crate::PluginStoreError;

/// The longest a handle lives, whatever its connection does (ADR-0086 §3).
pub const DELEGATED_CALLER_HANDLE_MAX_LIFETIME_MS: i64 = 10 * 60 * 1000;

/// A handle whose holder has not heartbeated it for this long is refused:
/// the replica holding the inbound connection heartbeats every minute while
/// the connection is open (ADR-0086 §3).
pub const DELEGATED_CALLER_HANDLE_HEARTBEAT_STALE_MS: i64 = 2 * 60 * 1000;

/// The longest `x-request-id` a plugin's call is journaled with.
pub const MAX_PLUGIN_REQUEST_ID_CHARS: usize = 128;

/// How many core calls one handle may make (ADR-0086 §3).
pub const DELEGATED_CALLER_HANDLE_MAX_CALLS: u32 = 50;

/// How long a delegated call's journal row is kept: as long as the broker
/// journal's ([`crate::BROKER_JOURNAL_RETENTION_MS`]).
pub const DELEGATED_CALL_JOURNAL_RETENTION_MS: i64 = crate::BROKER_JOURNAL_RETENTION_MS;

/// One DelegatedCallerHandle as stored. The value the Plugin presents is not
/// here: the store keys the row by its SHA-256.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegatedCallerHandle {
    /// Row id. Safe to log; not the credential.
    pub id: String,
    /// The one installation that may present it.
    pub installation_id: String,
    /// That installation's org.
    pub org: String,
    /// The caller's PrincipalToken, by row id. Re-read on every call, so a
    /// revoked or expired token stops its handles at once.
    pub token_id: String,
    /// The ApiOperation ids it may use: the endpoint operations' `may`,
    /// narrowed to the token's own operation list when it has one.
    pub operations: Vec<String>,
    /// Writes it may still make.
    pub writes_left: u32,
    /// Core calls it may still make.
    pub calls_left: u32,
    /// Unix-ms.
    pub created_at: i64,
    /// Unix-ms of the last heartbeat; the mint counts as one.
    pub heartbeat_at: i64,
    /// Unix-ms; at most [`DELEGATED_CALLER_HANDLE_MAX_LIFETIME_MS`] after
    /// `created_at`.
    pub expires_at: i64,
}

impl DelegatedCallerHandle {
    /// May it be presented at `now_ms`: not past its expiry, and heartbeated
    /// within [`DELEGATED_CALLER_HANDLE_HEARTBEAT_STALE_MS`]?
    pub fn is_live(&self, now_ms: i64) -> bool {
        now_ms < self.expires_at
            && now_ms - self.heartbeat_at < DELEGATED_CALLER_HANDLE_HEARTBEAT_STALE_MS
    }

    /// Does it allow the ApiOperation `operation`?
    pub fn allows(&self, operation: &str) -> bool {
        self.operations.iter().any(|o| o == operation)
    }
}

/// What spending one call of a handle did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegatedCallSpend {
    /// One call (and one write, when asked) was taken.
    Spent,
    /// It has no call left, or no write left for a write: nothing taken.
    Exhausted,
    /// It no longer exists or has expired: nothing taken.
    Gone,
}

/// One delegated call as the journal records it before its handle is spent
/// and before it runs. A call that cannot be journaled is not made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegatedCallJournalEntry {
    pub installation_id: String,
    pub org: String,
    pub handle_id: String,
    /// The Principal the call acts as.
    pub caller_subject: String,
    /// The PrincipalToken behind the handle, and its kind and OAuth client.
    pub token_id: String,
    pub token_kind: String,
    pub oauth_client: Option<String>,
    /// The ApiOperation of the route it called.
    pub operation: String,
    pub method: String,
    /// The path called, without its query.
    pub path: String,
    /// Minted by the server for this call.
    pub request_id: String,
    /// The `x-request-id` the plugin sent, cut to
    /// [`MAX_PLUGIN_REQUEST_ID_CHARS`]; its own correlation id, never ours.
    pub plugin_request_id: Option<String>,
    /// Unix-ms.
    pub started_at: i64,
}

/// Where PluginApi keeps its handles and journal.
#[async_trait]
pub trait DelegatedCallStore: Send + Sync {
    /// Store a freshly minted handle; `hash` is the SHA-256 (hex) of the
    /// value handed to the Plugin.
    async fn put_delegated_caller_handle(
        &self,
        handle: &DelegatedCallerHandle,
        hash: &str,
    ) -> Result<(), PluginStoreError>;

    /// The handle a presented value hashes to, live or not.
    async fn delegated_caller_handle_by_hash(
        &self,
        hash: &str,
    ) -> Result<Option<DelegatedCallerHandle>, PluginStoreError>;

    /// Take one call, and one write when `write`, from handle `id`, in one
    /// conditional write that refuses at zero and past expiry.
    async fn spend_delegated_caller_handle(
        &self,
        id: &str,
        write: bool,
        now_ms: i64,
    ) -> Result<DelegatedCallSpend, PluginStoreError>;

    /// Record that the connection the handle serves is still open. `false`
    /// when the handle is gone or expired.
    async fn heartbeat_delegated_caller_handle(
        &self,
        id: &str,
        now_ms: i64,
    ) -> Result<bool, PluginStoreError>;

    /// Delete handle `id` (its connection closed). Deleting an unknown id
    /// is a no-op.
    async fn delete_delegated_caller_handle(&self, id: &str) -> Result<(), PluginStoreError>;

    /// Delete every handle of `installation_id` (it was uninstalled or
    /// killed); returns how many.
    async fn delete_installation_delegated_caller_handles(
        &self,
        installation_id: &str,
    ) -> Result<u64, PluginStoreError>;

    /// Delete the handles expired at `now_ms`; returns how many.
    async fn delete_expired_delegated_caller_handles(
        &self,
        now_ms: i64,
    ) -> Result<u64, PluginStoreError>;

    /// Journal a call before it runs; returns the row's id.
    async fn journal_delegated_call(
        &self,
        entry: &DelegatedCallJournalEntry,
    ) -> Result<i64, PluginStoreError>;

    /// Record the status a journaled call answered with.
    async fn finish_delegated_call(
        &self,
        journal_id: i64,
        status: u16,
        now_ms: i64,
    ) -> Result<(), PluginStoreError>;

    /// Delete journal rows started before `started_before`; returns how
    /// many.
    async fn prune_delegated_call_journal(
        &self,
        started_before: i64,
    ) -> Result<u64, PluginStoreError>;
}

/// Why a presented handle is not honoured.
#[derive(Debug)]
pub enum HandleRefusal {
    /// No handle hashes to the value presented.
    Unknown,
    /// The handle belongs to another installation or another org.
    OtherInstallation,
    /// The handle is past its expiry, or its heartbeat is stale.
    Expired,
    /// The store could not be read.
    Store(PluginStoreError),
}

/// A handle its own installation presented, live when it was read. The only
/// way to journal a delegated call is through one
/// ([`PresentedHandle::journal`]).
pub struct PresentedHandle<'s> {
    store: &'s dyn DelegatedCallStore,
    handle: DelegatedCallerHandle,
    now_ms: i64,
}

/// A delegated call the journal holds. The only way to spend a handle is
/// through one, so a call that could not be recorded is not made.
pub struct JournaledCall<'s> {
    store: &'s dyn DelegatedCallStore,
    handle: DelegatedCallerHandle,
    journal_id: i64,
    now_ms: i64,
}

impl<'a> dyn DelegatedCallStore + 'a {
    /// The retention sweep (ADR-0086 §4): delete the handles expired at
    /// `now_ms`, then the journal rows older than
    /// [`DELEGATED_CALL_JOURNAL_RETENTION_MS`]. Returns how many rows went.
    /// A failed handle delete stops the sweep before the journal.
    pub async fn expire(&self, now_ms: i64) -> Result<u64, PluginStoreError> {
        let handles = self.delete_expired_delegated_caller_handles(now_ms).await?;
        let journal = self
            .prune_delegated_call_journal(now_ms - DELEGATED_CALL_JOURNAL_RETENTION_MS)
            .await?;
        Ok(handles + journal)
    }

    /// The handle a presented value hashes to, if installation
    /// `installation_id` of `org` may present it now. `now_ms` is awaited
    /// after the handle is read, so a handle that expires while it is read
    /// is refused.
    pub async fn presented_handle<'s>(
        &'s self,
        hash: &str,
        installation_id: &str,
        org: &str,
        now_ms: impl std::future::Future<Output = i64> + Send,
    ) -> Result<PresentedHandle<'s>, HandleRefusal> {
        let handle = match self.delegated_caller_handle_by_hash(hash).await {
            Ok(Some(handle)) => handle,
            Ok(None) => return Err(HandleRefusal::Unknown),
            Err(e) => return Err(HandleRefusal::Store(e)),
        };
        let now_ms = now_ms.await;
        if handle.installation_id != installation_id || handle.org != org {
            return Err(HandleRefusal::OtherInstallation);
        }
        if !handle.is_live(now_ms) {
            return Err(HandleRefusal::Expired);
        }
        Ok(PresentedHandle {
            store: self,
            handle,
            now_ms,
        })
    }
}

impl<'s> PresentedHandle<'s> {
    /// The stored handle.
    pub fn handle(&self) -> &DelegatedCallerHandle {
        &self.handle
    }

    /// The time the handle was found live at, unix-ms.
    pub fn now_ms(&self) -> i64 {
        self.now_ms
    }

    /// Journal the call before it runs and before the handle is spent.
    pub async fn journal(
        self,
        entry: &DelegatedCallJournalEntry,
    ) -> Result<JournaledCall<'s>, PluginStoreError> {
        let journal_id = self.store.journal_delegated_call(entry).await?;
        Ok(JournaledCall {
            store: self.store,
            handle: self.handle,
            journal_id,
            now_ms: self.now_ms,
        })
    }
}

impl JournaledCall<'_> {
    /// The journal row's id.
    pub fn journal_id(&self) -> i64 {
        self.journal_id
    }

    /// Does the handle allow the ApiOperation `operation`?
    pub fn grants(&self, operation: &str) -> bool {
        self.handle.allows(operation)
    }

    /// Take one call, and one write when `write`, from the handle, at the
    /// time it was found live.
    pub async fn spend(&self, write: bool) -> Result<DelegatedCallSpend, PluginStoreError> {
        self.store
            .spend_delegated_caller_handle(&self.handle.id, write, self.now_ms)
            .await
    }

    /// Record the status the call answered with, a refusal's included.
    pub async fn finish(&self, status: u16, now_ms: i64) -> Result<(), PluginStoreError> {
        self.store
            .finish_delegated_call(self.journal_id, status, now_ms)
            .await
    }

    /// The ApiOperation ids the handle may use.
    pub fn operations(&self) -> &[String] {
        &self.handle.operations
    }
}
