//! Webhook delivery outcomes (ADR-0083): what one delivery decided for each
//! Pipeline file, recorded once per `(connection, delivery id, file)`, so a
//! redelivery of the same delivery creates only the Runs it is missing and
//! never decides a Pipeline twice.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{DbError, OutboxMessage, RefusedRun, RunId, RunStatus, Timestamp};

/// How long a try of a delivery holds it (`webhook_deliveries.try_until`),
/// and how long a Run may stay mid-creation before a redelivery replaces it
/// and the leader's sweep ends it `Failed`: 10 minutes. Run creation is a
/// handful of writes, so a Run this old is not being written by a live try.
pub const UNFINISHED_CREATION_BOUND_MS: i64 = 600_000;

/// The key of one delivery outcome.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeliveryPipeline {
    /// The forge connection serving the event's repository.
    pub connection_id: String,
    pub delivery_id: String,
    /// The Pipeline file, `.scarab/<file>`.
    pub pipeline: String,
    /// The delivery row's forge kind (`github`, `forgejo`), for pruning.
    pub forge: String,
}

/// What a delivery decided for one Pipeline file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcomeKind {
    /// A Run was created.
    Run,
    /// Refused: at admission, a `when:` that could not be decided, or a file
    /// that does not compile.
    Refused,
    /// Matched, and not run: another file does not compile, or the head moved.
    NotRun,
    /// The trigger does not match.
    NoMatch,
    /// Every Step is excluded by its `when:`.
    AllExcluded,
    /// The target Environment does not allow the ref.
    RefNotAllowed,
}

impl DeliveryOutcomeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Refused => "refused",
            Self::NotRun => "not_run",
            Self::NoMatch => "no_match",
            Self::AllExcluded => "all_excluded",
            Self::RefNotAllowed => "ref_not_allowed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "run" => Self::Run,
            "refused" => Self::Refused,
            "not_run" => Self::NotRun,
            "no_match" => Self::NoMatch,
            "all_excluded" => Self::AllExcluded,
            "ref_not_allowed" => Self::RefNotAllowed,
            _ => return None,
        })
    }
}

/// The `reason_kind` of a `refused` outcome for a file that does not compile,
/// and of a `not_run` outcome another file's compile error stopped.
pub const REASON_COMPILE: &str = "compile";
/// The `reason_kind` of a `not_run` outcome whose commit is no longer the head.
pub const REASON_NOT_HEAD: &str = "not_head";

/// One recorded outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryOutcome {
    pub pipeline: String,
    pub outcome: DeliveryOutcomeKind,
    /// For `refused` and `not_run`.
    pub reason_kind: Option<String>,
    /// For `run`.
    pub run_id: Option<RunId>,
    /// For `refused`, the `refused_runs` row.
    pub refused_run_id: Option<i64>,
    pub at: Timestamp,
}

/// The answer of an outcome write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutcomeWrite {
    /// This write recorded the outcome, with everything it carried.
    Written,
    /// Another try recorded the key first (or replaced the Run this write
    /// meant to replace); nothing of this write remains. The outcome
    /// recorded, when the store could read it.
    Claimed(Option<DeliveryOutcome>),
}

/// A Run's first row written for a delivery: the outcome `run` naming it is
/// written in the same transaction. With `replaces`, the outcome already
/// names `replaces`, a Run whose creation never finished: the transaction
/// moves the outcome to the new Run only while it still names `replaces`,
/// and marks `replaces` replaced (`runs.replaced_by`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryRunClaim {
    pub key: DeliveryPipeline,
    pub replaces: Option<RunId>,
    pub at: Timestamp,
    /// When the delivery arrived (its row's time): what orders the Runs of
    /// a `replace-waiting` group (ADR-0092 §1), so a delivery handled
    /// slowly does not make its Run look newer than one that arrived after.
    pub arrived_at: Timestamp,
}

/// A `refused` or `not_run` outcome and what it writes in its transaction.
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryRefusal {
    pub outcome: DeliveryOutcomeKind,
    pub reason_kind: String,
    /// The `refused_runs` row, when there is one.
    pub refused: Option<RefusedRun>,
    /// The `failure` commit status, when there is one.
    pub status: Option<OutboxMessage>,
    /// The outcome names this Run, whose creation never finished: it is
    /// overwritten only while it still names it.
    pub replaces: Option<RunId>,
    pub at: Timestamp,
}

/// A Run as a redelivery sees it when an outcome names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCreationState {
    pub status: RunStatus,
    /// Its creation never finished.
    pub creating: bool,
    pub created_at: Timestamp,
    pub replaced_by: Option<RunId>,
}

/// The Idempotency key of the request that starts a Run, as the Run's row
/// keeps it: two SHA-256 digests in hex. The key itself is never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStartKey {
    /// Of the key and whose it is: at most one Run has this value
    /// (`runs.start_key`).
    pub key: String,
    /// Of the request the key came with (`runs.start_request`).
    pub request: String,
}

/// The answer of [`RunCreationStore::begin_keyed_run_creation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyedRunWrite {
    /// The Run's first row is written, and it holds the key.
    Written,
    /// Another Run holds the key; nothing was written.
    Held,
}

/// The Run that holds an Idempotency key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartKeyHolder {
    pub run: RunId,
    /// [`RunStartKey::request`] of the request that started it.
    pub request: String,
    pub status: RunStatus,
    /// Its creation has not finished, and it is `Pending`: it may still fail,
    /// and give the key back.
    pub creating: bool,
    pub created_at: Timestamp,
}

/// What a delivery is about, for the head rule of a later try (ADR-0083 §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HeadScope {
    /// A branch (a push): `origin_ref`.
    Ref(String),
    /// A pull request (its own events, and comments on it):
    /// `origin_pr_number`.
    PullRequest(i64),
}

impl HeadScope {
    /// The value stored on the delivery row (`webhook_deliveries.head_scope`)
    /// for a repository `org/project`.
    pub fn key(&self, org: &str, project: &str) -> String {
        match self {
            Self::Ref(r) => format!("{org}/{project}:{r}"),
            Self::PullRequest(n) => format!("{org}/{project}:pull/{n}"),
        }
    }
}

/// The head rule's question (ADR-0083 §5): did a delivery of the same ref
/// or pull request arrive after `after` at another commit than `head_sha`?
/// Deliveries are ordered by arrival on the store's clock; no Run is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadQuery {
    pub org: String,
    pub project: String,
    pub scope: HeadScope,
    /// The commit the delivery is about.
    pub head_sha: String,
    /// The delivery row's `at`.
    pub after: Timestamp,
}

/// Run creation (ADR-0083): a Run's first row, the creation that keeps it
/// out of [`active_runs`] until it finishes, a webhook delivery's outcome for
/// each Pipeline file, and the refused creations.
///
/// [`active_runs`]: crate::stores::RunStore::active_runs
#[async_trait]
pub trait RunCreationStore: Send + Sync {
    /// Create a new run in `Pending`, self-describing its `{ir_version,
    /// event_schema_version}` (ADR-0022).
    async fn create_run(
        &self,
        run: &RunId,
        ir_version: u32,
        event_schema_version: u32,
        at: Timestamp,
    ) -> Result<(), DbError>;

    /// Create a new run in `Pending`, as [`create_run`](Self::create_run) does,
    /// but left out of [`active_runs`] until
    /// [`finish_run_creation`](Self::finish_run_creation). For a caller that
    /// writes the run's params, policy and steps in separate calls: a
    /// scheduler tick between two of them would otherwise admit the run half
    /// written — launch a step without its params, launch a step `when:`
    /// excludes before it is Skipped, or start the run before its
    /// concurrency group exists. A run whose creation never finishes is
    /// never scheduled.
    ///
    /// [`active_runs`]: crate::stores::RunStore::active_runs
    async fn begin_run_creation(
        &self,
        run: &RunId,
        ir_version: u32,
        event_schema_version: u32,
        at: Timestamp,
    ) -> Result<(), DbError>;

    /// [`begin_run_creation`](Self::begin_run_creation) for a request with an
    /// Idempotency key: the run's first row holds `start` from its first
    /// write, unless another run holds the same [`RunStartKey::key`], and
    /// then nothing is written ([`KeyedRunWrite::Held`]). Two requests at the
    /// same moment, on two replicas too, never both write.
    ///
    /// The run holds the key as long as it exists, except that one that ends
    /// before its creation finished gives it back in the write that ends it:
    /// nothing of it ran, so the same request may start a run. A server from
    /// before the keys ends such a run and leaves it the key; this call and
    /// [`start_key_holder`](Self::start_key_holder) take the key from a run
    /// still creating and no longer `Pending`, and go on as if it were free.
    ///
    /// [`DbError::StartKeysUnenforced`] when the store cannot keep a key to
    /// one run now; nothing is written.
    async fn begin_keyed_run_creation(
        &self,
        run: &RunId,
        ir_version: u32,
        event_schema_version: u32,
        start: &RunStartKey,
        at: Timestamp,
    ) -> Result<KeyedRunWrite, DbError>;

    /// The run that holds the Idempotency key stored as `key`
    /// ([`RunStartKey::key`]), if any. Never one that ended before its
    /// creation finished: its key is given back first
    /// ([`begin_keyed_run_creation`](Self::begin_keyed_run_creation)).
    async fn start_key_holder(&self, key: &str) -> Result<Option<StartKeyHolder>, DbError>;

    /// Make a run from [`begin_run_creation`](Self::begin_run_creation) visible
    /// to [`active_runs`]: a compare-and-set on a run still
    /// creating, still `Pending` and not replaced (ADR-0083 §4). `false` when
    /// the run was ended (the creation sweep, a failed write) or replaced by
    /// a redelivery while it was being written: nothing changes, and the
    /// caller must not treat the run as created.
    ///
    /// [`active_runs`]: crate::stores::RunStore::active_runs
    async fn finish_run_creation(&self, run: &RunId) -> Result<bool, DbError>;

    /// [`begin_run_creation`](Self::begin_run_creation) for a webhook delivery
    /// (ADR-0083 §2): in one transaction, the run's first row and the
    /// delivery outcome `run` naming it — or, with `claim.replaces`, the
    /// outcome moved from that run to this one and that run marked replaced
    /// by it. When the key is already recorded (or no longer names
    /// `claim.replaces`), nothing is written and the answer is
    /// [`OutcomeWrite::Claimed`].
    async fn begin_delivery_run_creation(
        &self,
        run: &RunId,
        ir_version: u32,
        event_schema_version: u32,
        claim: &crate::DeliveryRunClaim,
    ) -> Result<crate::OutcomeWrite, DbError>;

    /// A run's status, whether its creation finished, when it was created and
    /// the run that replaced it, or `None` for an unknown run.
    async fn run_creation_state(
        &self,
        run: &RunId,
    ) -> Result<Option<crate::RunCreationState>, DbError>;

    /// A `refused` or `not_run` delivery outcome (ADR-0083 §2), in one
    /// transaction with its `refused_runs` row and its `failure` status
    /// outbox row, when it has them. With `refusal.replaces`, the outcome
    /// is overwritten only while it still names that run. A key already
    /// recorded is [`OutcomeWrite::Claimed`] and nothing is written.
    async fn record_delivery_refusal(
        &self,
        key: &crate::DeliveryPipeline,
        refusal: &crate::DeliveryRefusal,
    ) -> Result<crate::OutcomeWrite, DbError>;

    /// A `no_match`, `all_excluded` or `ref_not_allowed` delivery outcome:
    /// one insert. A key already recorded is [`OutcomeWrite::Claimed`].
    async fn record_delivery_outcome(
        &self,
        key: &crate::DeliveryPipeline,
        outcome: crate::DeliveryOutcomeKind,
        at: Timestamp,
    ) -> Result<crate::OutcomeWrite, DbError>;

    /// Every outcome recorded for one delivery, by Pipeline file.
    async fn delivery_outcomes(
        &self,
        connection_id: &str,
        delivery_id: &str,
    ) -> Result<Vec<crate::DeliveryOutcome>, DbError>;

    /// The head rule of a later try (ADR-0083 §5): whether the head of
    /// `q.scope` moved after `q.after`: a webhook delivery of the same scope
    /// (`webhook_deliveries.head_scope`) arrived later, at another commit.
    /// No Run is read.
    async fn head_moved(&self, q: &crate::HeadQuery) -> Result<bool, DbError>;

    /// Whether `run` came from [`begin_run_creation`](Self::begin_run_creation)
    /// and its creation never finished — still being written, or failed
    /// partway. `false` for a run created any other way, and for an unknown
    /// run.
    async fn run_creation_unfinished(&self, run: &RunId) -> Result<bool, DbError>;

    /// Runs still `Pending` whose creation never finished
    /// ([`run_creation_unfinished`](Self::run_creation_unfinished)) and that were
    /// created before `created_before`. The leader's sweep ends them `Failed`:
    /// the server stopped between [`begin_run_creation`](Self::begin_run_creation)
    /// and its finish or fail, and nothing else would.
    async fn unfinished_creations_before(
        &self,
        created_before: Timestamp,
    ) -> Result<Vec<RunId>, DbError>;

    /// Record a refused Run creation (ADR-0076).
    async fn record_refused_run(&self, refused: &crate::RefusedRun) -> Result<(), DbError>;

    /// A Project's refused Run creations, newest first, at most `limit`.
    async fn refused_runs_for_tenant(
        &self,
        org: &str,
        project: &str,
        limit: u32,
    ) -> Result<Vec<crate::RefusedRun>, DbError>;
}
