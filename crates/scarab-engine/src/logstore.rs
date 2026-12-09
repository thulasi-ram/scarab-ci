//! The log store's record types: one stored log (a **stream**), the rows of
//! its index, the writer port's refusals, and the sealed per-launch value
//! ledger of the **unit** a stream belongs to, with the cloud identity
//! credentials a launch admits, which the ledger records before the unit
//! can read them.
//!
//! A unit is what a launch creates: a step attempt `(run, step, attempt)` or
//! a shared service instance `(run, service:<name>, t<take>)`. A stream is a
//! unit's main container, or a sidecar `(run, <step>::service-<i>, attempt)`
//! of its step's unit. Both are named by a [`LogStreamId`].

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{AttemptId, DbError, LogChunkMeta, RunId, StepId, Timestamp};

/// One stream, or one unit: `(run, step key, attempt)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LogStreamId {
    pub run: RunId,
    pub step: StepId,
    pub attempt: AttemptId,
}

impl LogStreamId {
    pub fn new(run: &RunId, step: &StepId, attempt: &AttemptId) -> Self {
        Self {
            run: run.clone(),
            step: step.clone(),
            attempt: attempt.clone(),
        }
    }

    /// The unit this stream belongs to: a sidecar stream
    /// (`<step>::service-<i>`) belongs to its step's unit; every other
    /// stream is its own unit.
    pub fn unit(&self) -> LogStreamId {
        match self.step.0.rsplit_once("::service-") {
            Some((owner, _)) => LogStreamId {
                run: self.run.clone(),
                step: StepId(owner.to_string()),
                attempt: self.attempt.clone(),
            },
            None => self.clone(),
        }
    }
}

/// Which lease a writer of a stream holds. The store derives the lease's
/// resource from the stream it appends to ([`LogLease::resource`]), so a
/// writer holding one stream's lease cannot append to another stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogLease {
    /// The stream's tail lease (ADR-0051). A replica holds it while it
    /// reads the stream's source; every row it appends is fenced on its
    /// term.
    Tail,
    /// The lease of a writer that feeds the store directly (tests and
    /// tools): `append:<run>:<step>:<attempt>`. A reader of the log never
    /// takes it to mean the log is still being stored.
    Append,
}

impl LogLease {
    pub fn as_str(self) -> &'static str {
        match self {
            LogLease::Tail => "tail",
            LogLease::Append => "append",
        }
    }

    /// The lease resource of `stream` for this kind.
    ///
    /// The tail lease's `tail2:` prefix is new in 0.7, so a 0.7 tail never
    /// waits on a 0.6.x holder of the old `tail:` lease during a rollout.
    /// The store derives the same string from the stream id
    /// (`scarab_append_log_row` in migration 0099): keep the two in step.
    pub fn resource(self, stream: &LogStreamId) -> String {
        match self {
            LogLease::Tail => match stream.step.0.rsplit_once("::service-") {
                Some((owner, index)) => format!(
                    "tail2:{}:{owner}:sidecar-{index}:{}",
                    stream.run.0, stream.attempt.0
                ),
                None => format!(
                    "tail2:{}:{}:{}",
                    stream.run.0, stream.step.0, stream.attempt.0
                ),
            },
            LogLease::Append => format!(
                "append:{}:{}:{}",
                stream.run.0, stream.step.0, stream.attempt.0
            ),
        }
    }
}

/// A writer of a stream: the kind of lease it holds and its `(owner,
/// term)`. An append is fenced on the lease of that kind for the stream it
/// appends to, whatever lease the writer took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogWriter {
    pub lease: LogLease,
    pub owner: String,
    pub term: i64,
}

impl LogWriter {
    pub fn new(lease: LogLease, owner: impl Into<String>, term: i64) -> Self {
        Self {
            lease,
            owner: owner.into(),
            term,
        }
    }

    /// The writer that holds `held`, a lease of kind `lease`.
    pub fn holding(lease: LogLease, held: &crate::LeaderTerm) -> Self {
        Self::new(lease, held.owner(), held.term())
    }

    /// The lease row an append to `stream` is fenced on.
    pub fn fence(&self, stream: &LogStreamId) -> crate::LeaderTerm {
        crate::LeaderTerm::new(self.lease.resource(stream), self.owner.clone(), self.term)
    }
}

/// What an index row is. Only `Output` rows have a body; the others are
/// markers the server writes, never derived from a body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogRowKind {
    #[default]
    Output,
    /// The source restarted: the range before this row may be missing and
    /// the part after it may repeat lines.
    SourceRestarted,
    /// The rest of the log was not stored ([`NotStoredReason`]).
    NotStored,
    /// The end of the log could not be read.
    Incomplete,
}

impl LogRowKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LogRowKind::Output => "output",
            LogRowKind::SourceRestarted => "source_restarted",
            LogRowKind::NotStored => "not_stored",
            LogRowKind::Incomplete => "incomplete",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "output" => LogRowKind::Output,
            "source_restarted" => LogRowKind::SourceRestarted,
            "not_stored" => LogRowKind::NotStored,
            "incomplete" => LogRowKind::Incomplete,
            _ => return None,
        })
    }

    pub fn is_marker(self) -> bool {
        self != LogRowKind::Output
    }
}

/// Why the rest of a log was not stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotStoredReason {
    /// The unit has no value ledger, or its Pod was not made by a server
    /// that keeps one: an earlier Scarab version started it.
    NoLedger,
    /// The unit's value ledger was removed before the log could be read.
    LedgerPurged,
    /// The unit's secret values add up to more than the server redacts a
    /// log with (256 KiB, ADR-0082).
    ValuesTooLarge,
}

impl NotStoredReason {
    pub fn as_str(self) -> &'static str {
        match self {
            NotStoredReason::NoLedger => "no_ledger",
            NotStoredReason::LedgerPurged => "ledger_purged",
            NotStoredReason::ValuesTooLarge => "values_too_large",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "no_ledger" => NotStoredReason::NoLedger,
            "ledger_purged" => NotStoredReason::LedgerPurged,
            "values_too_large" => NotStoredReason::ValuesTooLarge,
            _ => return None,
        })
    }
}

/// The text a marker row stands for: shown as its own line in the web UI,
/// sent as an SSE `marker` event, and written as `[scarab] <text>` in a raw
/// download.
pub fn marker_text(kind: LogRowKind, reason: Option<NotStoredReason>) -> &'static str {
    match (kind, reason) {
        (LogRowKind::Output, _) => "",
        (LogRowKind::SourceRestarted, _) => {
            "the log source restarted; lines before this point may be missing or repeat"
        }
        (LogRowKind::NotStored, Some(NotStoredReason::LedgerPurged)) => {
            "the rest of this log was not stored: its secret values were removed before it \
             could be read"
        }
        (LogRowKind::NotStored, Some(NotStoredReason::ValuesTooLarge)) => {
            "the rest of this log was not stored: this step's secret values add up to more \
             than 256 KiB, more than a log is checked against"
        }
        (LogRowKind::NotStored, _) => {
            "the rest of this log was not stored: this step was started by an earlier Scarab \
             version, so its secret values are not known"
        }
        (LogRowKind::Incomplete, _) => "the end of this log could not be read",
    }
}

/// The body of an output row: where it is stored, its length and the
/// SHA-256 of its (redacted, uncompressed) bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogBody {
    pub object_key: String,
    pub len: u64,
    pub sha256: Vec<u8>,
}

/// The state of a stream. `Complete` and `Closed` take no further row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogStreamState {
    #[default]
    Open,
    /// The source's end was confirmed: every byte is stored.
    Complete,
    /// Given up, for a cause every replica would find.
    Closed,
}

impl LogStreamState {
    pub fn as_str(self) -> &'static str {
        match self {
            LogStreamState::Open => "open",
            LogStreamState::Complete => "complete",
            LogStreamState::Closed => "closed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "open" => LogStreamState::Open,
            "complete" => LogStreamState::Complete,
            "closed" => LogStreamState::Closed,
            _ => return None,
        })
    }

    pub fn is_terminal(self) -> bool {
        self != LogStreamState::Open
    }
}

/// One row a writer appends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLogRow {
    pub kind: LogRowKind,
    pub reason: Option<NotStoredReason>,
    /// `Output` only.
    pub body: Option<LogBody>,
    /// The ledger generation the body was redacted with; required for
    /// `Output`, which commits only while it is the unit's current one.
    pub values_gen: Option<i64>,
    /// A state set in the same transaction.
    pub then: Option<LogStreamState>,
}

impl NewLogRow {
    pub fn output(body: LogBody, values_gen: i64) -> Self {
        Self {
            kind: LogRowKind::Output,
            reason: None,
            body: Some(body),
            values_gen: Some(values_gen),
            then: None,
        }
    }

    pub fn marker(kind: LogRowKind, reason: Option<NotStoredReason>) -> Self {
        Self {
            kind,
            reason,
            body: None,
            values_gen: None,
            then: None,
        }
    }

    pub fn then(mut self, state: LogStreamState) -> Self {
        self.then = Some(state);
        self
    }
}

/// Why a fenced append (or state change) was refused. Nothing was written.
#[derive(Debug, thiserror::Error)]
pub enum LogAppendError {
    /// The caller's tail lease term no longer holds.
    #[error("not the stream's writer: its tail lease moved")]
    NotWriter,
    /// The stream is `complete` or `closed`.
    #[error("the stream takes no further row")]
    Closed,
    /// The unit's ledger moved to generation `gen` since the batch was
    /// redacted.
    #[error("the unit's secret values changed (generation {gen})")]
    ValuesChanged { gen: i64 },
    /// An output row for a unit with no ledger.
    #[error("the unit has no value ledger")]
    NoLedger,
    /// An output row for a unit whose ledger was purged.
    #[error("the unit's value ledger was purged")]
    LedgerPurged,
    #[error(transparent)]
    Db(#[from] DbError),
}

/// A stream's `log_streams` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogStreamRow {
    pub next_seq: u64,
    pub byte_len: u64,
    /// The first seq of the current part (after the newest
    /// `source_restarted` row).
    pub part_start_seq: u64,
    pub state: LogStreamState,
    pub pruned: bool,
    /// When a final read of the stream first could not proceed: the start
    /// of the durable final-read budget.
    pub final_since: Option<i64>,
}

/// A unit's `log_units` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogUnitRow {
    pub gen: i64,
    pub handle: Option<String>,
    pub started_at: Option<i64>,
    pub settled_at: Option<i64>,
    pub revoke_attempted_at: Option<i64>,
    pub purged: bool,
    /// When the row was created: of two units with one handle (a Pod name
    /// hash collision), the newer is the one a handle names.
    pub created_at: i64,
    /// How many streams the unit has: its main container and one per
    /// sidecar service of its step. Its ledger is purged after its last
    /// stream ends only once this many stream rows are terminal.
    pub stream_count: i32,
    /// Failed revocations by the ledger sweep, and when it tries again.
    pub revoke_failures: i32,
    pub revoke_retry_at: Option<i64>,
}

/// One sealed generation of a unit's ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedGeneration {
    pub gen: i64,
    pub sealed: Vec<u8>,
    pub created_at: i64,
    /// When every minted forge token in it was revoked: it is not revoked
    /// again.
    pub revoked_at: Option<i64>,
}

/// A unit's ledger as stored: its row and every generation present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLedgerRows {
    pub unit: LogUnitRow,
    pub generations: Vec<SealedGeneration>,
}

/// A unit the purge sweep may purge, and whether its oldest generation is
/// past the hard cap (then it is purged even if its revocation failed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeCandidate {
    pub unit: LogStreamId,
    pub row: LogUnitRow,
    pub past_cap: bool,
}

/// A unit that left `Running` with a stream that is not terminal, found by
/// the pending-final-read query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFinalRead {
    pub unit: LogStreamId,
    /// The executor handle recorded for it: the unit's `log_units.handle`,
    /// else the attempt's or service's recorded handle.
    pub handle: Option<String>,
    /// `false`: the unit has no `log_units` row (an earlier version launched
    /// it, or it never launched).
    pub has_ledger: bool,
    /// The unit has rows stored, or was seen running: a stream of a unit
    /// with no ledger gets `not_stored` then, else nothing.
    pub started: bool,
    /// The unit's `stream_count` (1 for a unit with no ledger: its sidecars
    /// are read from its step's spec).
    pub stream_count: i32,
}

/// Where each leg of the pending-final-read query resumes: after the last
/// key a pass read, or from the start (`None`). A leg that returned fewer
/// rows than its limit starts again from the start (it wraps), so a window
/// of units that keep failing cannot hide the units behind it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingReadCursor {
    /// Units with a ledger (`log_units`), by `(run, step, attempt)`.
    pub ledger: Option<LogStreamId>,
    /// Units an earlier version launched (`log_legacy_units`).
    pub legacy: Option<LogStreamId>,
    /// Step attempts claimed since the log store's epoch with no ledger, by
    /// `(started_at, run, step, attempt)`.
    pub recent: Option<(i64, LogStreamId)>,
}

/// One page of the pending-final-read query and the cursor for the next.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingReads {
    pub reads: Vec<PendingFinalRead>,
    pub next: PendingReadCursor,
}

/// How far before the log store's epoch (the migration that added the
/// ledger) a step attempt with no ledger is still read once more: the
/// server's clock (`attempts.started_at`) and the database's (the epoch)
/// may differ by this much. An attempt this wrongly includes is closed
/// with `not_stored`, which stores nothing.
pub const PENDING_EPOCH_SKEW_MS: i64 = 120_000;

/// How long after its claim a step attempt with no ledger is still read
/// once more: the longest step timeout and a day.
pub const PENDING_RECENT_WINDOW_MS: i64 =
    (scarab_pipeline::MAX_STEP_TIMEOUT_SECS as i64 + 24 * 3600) * 1000;

/// What kind of value a launch mounts into a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountedValueKind {
    ForgeToken,
    Secret,
    RegistryAuth,
    RegistryCredential,
    /// A cloud identity's token (ADR-0090), at a launch or a refresh.
    CloudIdentityToken,
    /// A `certificate` cloud identity's credential document (ADR-0090), or
    /// a string in it, at a launch or a refresh.
    CloudIdentityCredential,
    /// The token a Step presents to the credential server in its Pod
    /// (ADR-0090), at a launch.
    CredentialServerToken,
    /// A cloud identity a refresh stopped renewing for the rest of the
    /// Attempt (withheld, or the Step no longer admitted): no value, and
    /// its `identity` names it. Durable, so a peer or a restarted server
    /// does not decide it again.
    CloudIdentityStopped,
    /// A kind this server does not mount, read from a stored ledger: the
    /// per-step OIDC token 0.17 and earlier minted (`oidc_token`), or a kind
    /// a newer server records. Its value is redacted like any other. Never
    /// written.
    #[serde(other)]
    Other,
}

impl MountedValueKind {
    /// A cloud identity's credential: a token or a credential document.
    pub fn is_cloud_identity(self) -> bool {
        matches!(
            self,
            MountedValueKind::CloudIdentityToken | MountedValueKind::CloudIdentityCredential
        )
    }
}

/// A cloud identity one launch of a Step admitted (ADR-0090), with the
/// credential made for it at that launch or refresh. Its `Debug` leaves the
/// credential out, so a logged [`StepSpec`](crate::StepSpec) never carries one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedCloudIdentity {
    /// The name the Step asked for it by.
    pub name: String,
    /// The identity's id, the credential's subject.
    pub id: String,
    /// The id of the Environment the credential names; `None` in a Run with
    /// no Environment, which a credential names as `none`.
    pub environment: Option<String>,
    pub credential: AdmittedCredential,
    /// When the credential was made, unix seconds.
    pub issued_at: i64,
    /// When the credential expires, unix seconds.
    pub expires_at: i64,
}

/// The credential a Step receives for one cloud identity.
#[derive(Clone, PartialEq, Eq)]
pub enum AdmittedCredential {
    /// A `token` identity's signed token (a compact JWT), written to
    /// [`cloud_identity_token_file`](scarab_pipeline::cloud_identity_token_file).
    Token(String),
    /// A `certificate` identity's credential document, from the plugin that
    /// serves it, written to
    /// [`cloud_identity_credentials_file`](scarab_pipeline::cloud_identity_credentials_file),
    /// and the variables the plugin's manifest binds, resolved. Never the
    /// certificate or its key.
    Document {
        document: Vec<u8>,
        env: Vec<(String, String)>,
        /// The Step reads the document through the credential server: the
        /// manifest binds a variable to the server's address.
        served: bool,
    },
}

impl std::fmt::Debug for AdmittedCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdmittedCredential::Token(_) => f.write_str("Token([elided])"),
            AdmittedCredential::Document { env, .. } => write!(f, "Document([elided], {env:?})"),
        }
    }
}

impl AdmittedCloudIdentity {
    /// The token of a `token` identity.
    pub fn token(&self) -> Option<&str> {
        match &self.credential {
            AdmittedCredential::Token(t) => Some(t),
            AdmittedCredential::Document { .. } => None,
        }
    }

    /// The variables the credential sets in the Step container.
    pub fn env(&self) -> &[(String, String)] {
        match &self.credential {
            AdmittedCredential::Token(_) => &[],
            AdmittedCredential::Document { env, .. } => env,
        }
    }

    /// Whether the Step reads this credential through the credential
    /// server.
    pub fn served(&self) -> bool {
        matches!(
            self.credential,
            AdmittedCredential::Document { served: true, .. }
        )
    }
}

impl crate::StepSpec {
    /// The admitted identities the Step reads through the credential server
    /// (ADR-0090). The backend runs the server in the Step's Pod when there
    /// is one, serving each of them.
    pub fn served_identities(&self) -> impl Iterator<Item = &AdmittedCloudIdentity> {
        self.admitted_identities.iter().filter(|a| a.served())
    }
}

/// The cloud identity a [`MountedValueKind::CloudIdentityToken`] or
/// [`MountedValueKind::CloudIdentityCredential`] value is the credential
/// of: which identities a unit holds credentials for, and until when, is
/// read back from its ledger to refresh them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MountedIdentity {
    /// The name the Step asked for it by.
    pub name: String,
    /// The identity's id when the credential was made: a refresh renews
    /// the credential only while the name still resolves to this id.
    pub id: String,
    /// When the credential was made, unix seconds.
    pub issued_at: i64,
    /// When the credential expires, unix seconds: for a credential
    /// document, what the plugin that served it reported.
    pub expires_at: i64,
}

/// The longest a `certificate` identity's credential document may live
/// (ADR-0090), counted from when it was issued: core refuses a plugin's
/// answer that expires later. A document's value stays in its unit's
/// redaction set this long ([`MountedValue::redacted_until`]).
pub const MAX_CREDENTIAL_DOCUMENT_LIFETIME_SECS: i64 = 12 * 3600;

/// A repository a forge token is for.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MountedRepo {
    pub owner: String,
    pub name: String,
}

/// One value a launch mounts into a unit, as a ledger generation records it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MountedValue {
    pub kind: MountedValueKind,
    /// The value's bytes, base64 in JSON.
    #[serde(with = "b64")]
    pub value: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<MountedRepo>,
    /// A forge token the forge minted for this launch (revocable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minted: Option<bool>,
    /// The identity a cloud identity token is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<MountedIdentity>,
}

impl MountedValue {
    /// When the value stops being usable, unix seconds, for a kind that
    /// records one: a cloud identity token's expiry, beside it in
    /// [`MountedIdentity`]. `None` for a value that never expires as far as
    /// the ledger knows (a secret, a forge token, a registry credential).
    /// A later credential kind with an expiry returns it here.
    pub fn expires_at(&self) -> Option<i64> {
        match self.kind {
            k if k.is_cloud_identity() => self.identity.as_ref().map(|i| i.expires_at),
            _ => None,
        }
    }

    /// Until when, unix seconds, a log is redacted with the value; `None`
    /// for always. A token core signed: its expiry, which core set. A
    /// credential document, and each string recorded from it: when it was
    /// issued plus [`MAX_CREDENTIAL_DOCUMENT_LIFETIME_SECS`], the latest
    /// expiry core accepts. Its declared expiry is the plugin's word, and a
    /// plugin that reports one too early would otherwise leave cloud
    /// credentials that still work unredacted; that expiry only ends the
    /// value's count toward the size cap ([`Self::expires_at`]).
    pub fn redacted_until(&self) -> Option<i64> {
        let identity = self.identity.as_ref();
        match self.kind {
            MountedValueKind::CloudIdentityToken => identity.map(|i| i.expires_at),
            MountedValueKind::CloudIdentityCredential => identity.map(|i| {
                i.issued_at
                    .saturating_add(MAX_CREDENTIAL_DOCUMENT_LIFETIME_SECS)
            }),
            _ => None,
        }
    }
}

mod b64 {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD
            .decode(s)
            .map_err(serde::de::Error::custom)
    }
}

impl crate::StepSpec {
    /// Every value this launch spec mounts where the unit's containers can
    /// read it: the forge token, each resolved secret, the
    /// registry dockerconfigjson with each credential in it, the
    /// forge-derived registry credential, each cloud identity's token, and
    /// the credential server's token. Empty values are left out. The workspace and results tokens are not
    /// here: the fetcher and the egress sidecar hold them, and their output
    /// is not stored.
    pub fn mounted_secret_values(&self) -> Vec<MountedValue> {
        let mut out = Vec::new();
        let mut push = |kind, value: Vec<u8>, repo: Option<MountedRepo>, minted| {
            if !value.is_empty() {
                out.push(MountedValue {
                    kind,
                    value,
                    repo,
                    minted,
                    identity: None,
                });
            }
        };
        if let Some(config) = &self.forge_token {
            if let Some(c) = &config.credential {
                push(
                    MountedValueKind::ForgeToken,
                    c.token.clone().into_bytes(),
                    Some(MountedRepo {
                        owner: config.owner.clone(),
                        name: config.name.clone(),
                    }),
                    Some(c.minted),
                );
            }
        }
        for (_, value) in self.resolved_secrets.iter() {
            push(MountedValueKind::Secret, value.clone(), None, None);
        }
        if let Some(r) = &self.registry_auth {
            for v in r.secret_values() {
                push(MountedValueKind::RegistryAuth, v.into_bytes(), None, None);
            }
            if let Some(cred) = &r.derived_auth {
                // The dockerconfigjson the executor builds from it.
                use base64::Engine;
                let auth = base64::engine::general_purpose::STANDARD
                    .encode(format!("{}:{}", cred.username, cred.token));
                let json =
                    serde_json::json!({ "auths": { cred.registry.clone(): { "auth": auth } } })
                        .to_string();
                push(
                    MountedValueKind::RegistryCredential,
                    json.into_bytes(),
                    None,
                    None,
                );
            }
        }
        if let Some(token) = &self.credential_server_token {
            push(
                MountedValueKind::CredentialServerToken,
                token.clone().into_bytes(),
                None,
                None,
            );
        }
        out.extend(self.identity_credential_values());
        out
    }

    /// The cloud identity credentials this spec carries
    /// ([`admitted_identities`](crate::StepSpec::admitted_identities)), each
    /// naming its identity and when it expires: what a refresh records
    /// before it writes them.
    ///
    /// A credential document is recorded whole and, when it is JSON, each
    /// string value in it of at least [`MIN_DOCUMENT_STRING_BYTES`] bytes as
    /// well ([`document_strings`]): a Step that prints one key of the
    /// document (an access key, a session token) prints a value its log is
    /// redacted with. Core does not know which strings are secret, so it
    /// records each long one.
    pub fn identity_credential_values(&self) -> Vec<MountedValue> {
        let mut out = Vec::new();
        for a in &self.admitted_identities {
            let identity = MountedIdentity {
                name: a.name.clone(),
                id: a.id.clone(),
                issued_at: a.issued_at,
                expires_at: a.expires_at,
            };
            let mut push = |kind: MountedValueKind, value: Vec<u8>| {
                out.push(MountedValue {
                    kind,
                    value,
                    repo: None,
                    minted: None,
                    identity: Some(identity.clone()),
                })
            };
            match &a.credential {
                AdmittedCredential::Token(t) if !t.is_empty() => {
                    push(MountedValueKind::CloudIdentityToken, t.clone().into_bytes())
                }
                AdmittedCredential::Token(_) => {}
                AdmittedCredential::Document { document, .. } => {
                    if document.is_empty() {
                        continue;
                    }
                    push(MountedValueKind::CloudIdentityCredential, document.clone());
                    for s in document_strings(document) {
                        push(MountedValueKind::CloudIdentityCredential, s);
                    }
                }
            }
        }
        out
    }
}

/// The shortest string of a credential document recorded on its own
/// ([`StepSpec::identity_credential_values`]): shorter ones (a version, a
/// type, a date) are not secret and would redact ordinary log text.
pub const MIN_DOCUMENT_STRING_BYTES: usize = 16;

/// Each string value of JSON `document` of at least
/// [`MIN_DOCUMENT_STRING_BYTES`] bytes decoded, in every form a Step may
/// print it, each once: decoded (`a/b`), as the document spells it between
/// its quotes (`a\/b`, `\u0061`), and as a JSON encoder writes it (`jq`
/// prints `a/b`, a `"` as `\"`). Nothing when `document` is not JSON.
fn document_strings(document: &[u8]) -> Vec<Vec<u8>> {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(document) else {
        return Vec::new();
    };
    let mut decoded = Vec::new();
    long_strings(&json, &mut decoded);
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut add = |form: Vec<u8>| {
        if !out.contains(&form) {
            out.push(form);
        }
    };
    for s in &decoded {
        add(s.clone().into_bytes());
        let encoded = serde_json::to_string(s).unwrap_or_default();
        add(encoded[1..encoded.len() - 1].as_bytes().to_vec());
    }
    for raw in raw_string_literals(document) {
        if serde_json::from_slice::<String>(&[b"\"", raw, b"\""].concat())
            .is_ok_and(|s| decoded.contains(&s))
        {
            add(raw.to_vec());
        }
    }
    out
}

/// The contents (between the quotes, escapes as written) of every string
/// literal in JSON text `text`, keys included.
fn raw_string_literals(text: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < text.len() {
        if text[i] != b'"' {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut j = start;
        while j < text.len() && text[j] != b'"' {
            j += if text[j] == b'\\' { 2 } else { 1 };
        }
        if j >= text.len() {
            break;
        }
        out.push(&text[start..j]);
        i = j + 1;
    }
    out
}

/// Every string in `value` of at least [`MIN_DOCUMENT_STRING_BYTES`] bytes,
/// each once, in document order.
fn long_strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) if s.len() >= MIN_DOCUMENT_STRING_BYTES => {
            if !out.contains(s) {
                out.push(s.clone());
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| long_strings(v, out)),
        serde_json::Value::Object(map) => map.values().for_each(|v| long_strings(v, out)),
        _ => {}
    }
}

/// How long after a unit settles (or its run ends) its ledger is kept at
/// most, whatever its streams.
pub const LEDGER_SETTLED_KEEP_MS: i64 = 3600 * 1000;

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a Step that prints one line of the document file, where a
    /// string is spelled with its escapes, and gets it unredacted.
    #[test]
    fn a_document_string_is_recorded_decoded_and_as_written() {
        let doc = br#"{"Token":"abc\/def\/ghi+jkl==","Quote":"sixteen \"bytes\" or more","Short":"a\/b"}"#;
        let forms: Vec<String> = document_strings(doc)
            .into_iter()
            .map(|f| String::from_utf8(f).unwrap())
            .collect();
        assert_eq!(
            forms,
            // Keys in order, then each form as the document spells it.
            [
                r#"sixteen "bytes" or more"#,
                r#"sixteen \"bytes\" or more"#,
                "abc/def/ghi+jkl==",
                r"abc\/def\/ghi+jkl==",
            ]
        );
        assert!(document_strings(b"not json").is_empty());
    }

    #[test]
    fn a_sidecar_stream_belongs_to_its_steps_unit() {
        let s = LogStreamId::new(
            &RunId("r".into()),
            &StepId("build::service-1".into()),
            &AttemptId("a1".into()),
        );
        assert_eq!(s.unit().step, StepId("build".into()));
        let svc = LogStreamId::new(
            &RunId("r".into()),
            &StepId("service:db".into()),
            &AttemptId("t1".into()),
        );
        assert_eq!(svc.unit(), svc);
    }

    #[test]
    fn a_writer_is_fenced_on_the_lease_of_the_stream_it_appends_to() {
        let main = LogStreamId::new(
            &RunId("r".into()),
            &StepId("build".into()),
            &AttemptId("a1".into()),
        );
        let side = LogStreamId::new(
            &RunId("r".into()),
            &StepId("build::service-1".into()),
            &AttemptId("a1".into()),
        );
        let w = LogWriter::new(LogLease::Tail, "o", 3);
        assert_eq!(w.fence(&main).resource(), "tail2:r:build:a1");
        assert_eq!(w.fence(&side).resource(), "tail2:r:build:sidecar-1:a1");
        assert_eq!(
            LogLease::Append.resource(&main),
            "append:r:build:a1".to_string()
        );
    }

    #[test]
    fn a_ledger_generation_round_trips_bytes() {
        let v = MountedValue {
            kind: MountedValueKind::Secret,
            value: vec![0, 255, b'a'],
            repo: None,
            minted: None,
            identity: None,
        };
        let json = serde_json::to_string(&vec![v.clone()]).unwrap();
        let back: Vec<MountedValue> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, vec![v]);
    }

    /// A generation 0.17 wrote with the per-step OIDC token still reads, and
    /// its value is still one to redact.
    #[test]
    fn a_ledger_generation_with_an_oidc_token_still_reads() {
        let back: Vec<MountedValue> =
            serde_json::from_str(r#"[{"kind":"oidc_token","value":"ZXlKLnguc2ln"}]"#).unwrap();
        assert_eq!(back[0].kind, MountedValueKind::Other);
        assert_eq!(back[0].value, b"eyJ.x.sig");
        assert_eq!(back[0].expires_at(), None);
    }
}

/// The ledger sweep's wait after a unit's first failed revocation; it
/// doubles with each failure up to [`LEDGER_REVOKE_BACKOFF_MAX_MS`].
pub const LEDGER_REVOKE_BACKOFF_MS: i64 = 60 * 1000;
pub const LEDGER_REVOKE_BACKOFF_MAX_MS: i64 = 3600 * 1000;

/// The wait after `failures` failed revocations of a unit.
pub fn ledger_revoke_backoff_ms(failures: i32) -> i64 {
    let doublings = failures.saturating_sub(1).clamp(0, 16) as u32;
    LEDGER_REVOKE_BACKOFF_MS
        .saturating_mul(1 << doublings)
        .min(LEDGER_REVOKE_BACKOFF_MAX_MS)
}

/// The log store's index: each stream's rows and state, fenced on the
/// writer's lease, and each unit's sealed ledger of minted values from its
/// launch until the purge sweep deletes it.
#[async_trait]
pub trait LogStore: Send + Sync {
    /// Append one row to `stream`'s index, fenced on `writer` (I3): the
    /// lease of `writer.lease`'s kind **for this stream**, whose resource the
    /// store derives from the stream id ([`crate::LogLease::resource`]), held
    /// by `(owner, term)`. In one transaction: that lease row is held `FOR
    /// SHARE`; the `log_streams` row is locked, or created from the rows
    /// already stored when missing, unless the run's log was pruned (then
    /// [`LogAppendError::Closed`]); a stream that is not `open` refuses
    /// ([`LogAppendError::Closed`]); an `Output` row refuses a unit with no
    /// `log_units` row, a purged one, or a `values_gen` that is not the
    /// unit's current generation; the row takes the next `seq` and
    /// `byte_offset` (a conflict is an error, never dropped); the stream's
    /// `next_seq`, `byte_len`, `part_start_seq` (after a `source_restarted`
    /// row) and `state` (`row.then`) are updated. The unit is the one the
    /// stream belongs to ([`LogStreamId::unit`](crate::LogStreamId::unit)).
    async fn append_log_row(
        &self,
        stream: &crate::LogStreamId,
        row: &crate::NewLogRow,
        writer: &crate::LogWriter,
        now: Timestamp,
    ) -> Result<LogChunkMeta, crate::LogAppendError>;

    /// Set `stream`'s state to `Complete` or `Closed`, fenced like
    /// [`append_log_row`](Self::append_log_row). A stream already terminal
    /// refuses ([`LogAppendError::Closed`]).
    /// Creates the row when missing.
    async fn set_log_stream_state(
        &self,
        stream: &crate::LogStreamId,
        writer: &crate::LogWriter,
        state: crate::LogStreamState,
        now: Timestamp,
    ) -> Result<(), crate::LogAppendError>;

    /// Start `stream`'s durable final-read budget at `now` if it has not
    /// started, fenced like [`append_log_row`](Self::append_log_row); returns
    /// when it started.
    async fn start_log_final_budget(
        &self,
        stream: &crate::LogStreamId,
        writer: &crate::LogWriter,
        now: Timestamp,
    ) -> Result<i64, crate::LogAppendError>;

    /// `stream`'s `log_streams` row, if it has one.
    async fn log_stream_row(
        &self,
        stream: &crate::LogStreamId,
    ) -> Result<Option<crate::LogStreamRow>, DbError>;

    /// The index rows of one attempt's stream, ordered by `seq`.
    async fn log_chunks(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Vec<LogChunkMeta>, DbError> {
        self.log_chunks_from(run, step, attempt, 0).await
    }

    /// The rows of [`Self::log_chunks`] with `seq >= from_seq`, ordered by
    /// `seq`. A live log poll reads only the rows it has not seen (git-bug
    /// 209ef14) instead of the whole index every pass.
    async fn log_chunks_from(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        from_seq: u64,
    ) -> Result<Vec<LogChunkMeta>, DbError>;

    /// Write a unit's ledger at launch (I7): in one transaction, upsert its
    /// `log_units` row (setting `handle` when given) and, with `sealed`,
    /// insert generation `expected_gen + 1` sealed under that number and
    /// clear the unit's `revoke_attempted_at` (the new generation's tokens
    /// are not revoked yet). [`DbError::Conflict`] when the unit's generation is no longer
    /// `expected_gen` (another launch wrote one; the caller reloads), or
    /// when the unit is purged. Returns the unit's generation after it.
    async fn write_log_unit(
        &self,
        unit: &crate::LogStreamId,
        handle: Option<&str>,
        expected_gen: i64,
        sealed: Option<&[u8]>,
        now: Timestamp,
    ) -> Result<i64, DbError>;

    /// A unit's ledger as stored: its row and every generation present.
    /// `None`: the unit has no `log_units` row.
    async fn log_unit_ledger(
        &self,
        unit: &crate::LogStreamId,
    ) -> Result<Option<crate::LogLedgerRows>, DbError>;

    /// The unit whose `log_units.handle` is `handle`; of several (a Pod
    /// name hash collision), the newest row.
    async fn log_unit_by_handle(&self, handle: &str)
        -> Result<Option<crate::LogStreamId>, DbError>;

    /// Record that the unit's process started (first write wins).
    async fn mark_log_unit_started(
        &self,
        unit: &crate::LogStreamId,
        at: Timestamp,
    ) -> Result<(), DbError>;

    /// How many stored ledger generations (`log_unit_values` rows; a purged
    /// unit has none) do not start with `seal_prefix`: the version byte and
    /// active key fingerprint every seal under the active master key starts
    /// with. Key rotation counts them as rows under a non-active key.
    async fn count_log_values_not_sealed_with(&self, seal_prefix: &[u8]) -> Result<u64, DbError>;

    /// Record that every minted forge token of generation `gen` of `unit`'s
    /// ledger was revoked (first write wins): it is not revoked again.
    async fn mark_log_generation_revoked(
        &self,
        unit: &crate::LogStreamId,
        gen: i64,
        at: Timestamp,
    ) -> Result<(), DbError>;

    /// Record a failed revocation of `unit`'s tokens by the ledger sweep:
    /// one more failure, and no retry before
    /// [`ledger_revoke_backoff_ms`] after
    /// `now`.
    async fn record_log_unit_revoke_failure(
        &self,
        unit: &crate::LogStreamId,
        now: Timestamp,
    ) -> Result<(), DbError>;

    /// Record that every revocation of the unit's minted tokens succeeded:
    /// set `revoke_attempted_at` (first write wins) only while every
    /// generation of its ledger is marked revoked, read in the same
    /// statement, so a generation written since the caller read the ledger
    /// leaves the unit unmarked.
    async fn mark_log_unit_revoked(
        &self,
        unit: &crate::LogStreamId,
        at: Timestamp,
    ) -> Result<(), DbError>;

    /// Set `settled_at = now` on every unit that has none and is no longer
    /// running in the store: a step attempt that has an outcome, a shared
    /// service that is torn down or failed, or any unit of a terminal run.
    /// Every settle path reaches it, because it reads the settled state
    /// rather than being called by each path. Returns how many it set.
    async fn settle_log_units(&self, now: Timestamp) -> Result<u64, DbError>;

    /// Purge a unit's ledger in one transaction, only if its generation is
    /// still `through_gen`, the one the caller decided on: delete its
    /// generations and set `purged`. Returns whether it purged. A
    /// generation written since the decision holds tokens the decision did
    /// not see, so the unit stays for a later pass; a unit with no row, or
    /// purged already, is not purged again. A purged unit reads as "not
    /// ledger-complete".
    async fn purge_log_unit(
        &self,
        unit: &crate::LogStreamId,
        through_gen: i64,
    ) -> Result<bool, DbError>;

    /// Record how many streams `unit` has (its main stream and one per
    /// sidecar service), before its launch writes anything the unit can
    /// read. A unit whose launch never recorded it has 1.
    async fn set_log_unit_stream_count(
        &self,
        unit: &crate::LogStreamId,
        count: i32,
    ) -> Result<(), DbError>;

    /// Whether every stream of `unit` is terminal: `stream_count` of its
    /// streams (its main stream and its sidecar streams) have a row in
    /// `complete` or `closed`, and none is `open`. A stream that has stored
    /// nothing yet has no row, so it is not terminal. `false` for a unit
    /// with no `log_units` row.
    async fn log_unit_streams_all_terminal(
        &self,
        unit: &crate::LogStreamId,
    ) -> Result<bool, DbError>;

    /// Units not purged that the purge sweep may purge at `now`: settled
    /// more than [`LEDGER_SETTLED_KEEP_MS`]
    /// ago, of a run terminal that long, or not running in the store with
    /// their oldest generation older than `hard_cap_ms`. A step still
    /// running, or a live shared service, is never returned by age. A unit
    /// whose revocation is backing off (`revoke_retry_at` after `now`) is
    /// left out unless it is past the cap. Oldest first: by `settled_at`
    /// (none first), then `(run, step, attempt)`.
    async fn log_units_to_purge(
        &self,
        now: Timestamp,
        hard_cap_ms: i64,
        limit: u32,
    ) -> Result<Vec<crate::PurgeCandidate>, DbError>;

    /// Units that left `Running` with a stream that is not terminal, so a
    /// replica reads them once more though no tail of this process saw them
    /// end, in three legs of at most `limit` each, each resuming after
    /// `cursor`'s key for it:
    /// - settled `log_units` rows not purged, of a run not pruned, with
    ///   fewer than `stream_count` terminal streams (a stream with no row
    ///   is not terminal);
    /// - `log_legacy_units` (units running when the ledger was added) that
    ///   are no longer running;
    /// - step attempts claimed since [`PENDING_EPOCH_SKEW_MS`]
    ///   before the log store's epoch and within
    ///   [`PENDING_RECENT_WINDOW_MS`] of
    ///   `now`, that have an outcome, no `log_units` row, no legacy row,
    ///   and a main stream that is not terminal.
    async fn pending_final_reads(
        &self,
        now: Timestamp,
        cursor: &crate::PendingReadCursor,
        limit: u32,
    ) -> Result<crate::PendingReads, DbError>;

    /// Forget a unit of `log_legacy_units` once its streams are closed.
    async fn forget_log_legacy_unit(&self, unit: &crate::LogStreamId) -> Result<(), DbError>;
}
