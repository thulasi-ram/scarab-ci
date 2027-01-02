//! Outbound ports for the engine. All are `async-trait` and therefore
//! `dyn`-safe, so the engine holds `&dyn Db`, `&dyn Clock`, `&dyn Executor`
//! and tests substitute fakes (see `scarab-testkit`).

pub use crate::executor::{
    AdmittedCloudIdentity, AdmittedCredential, ConditionCheck, ExecHandle, ExecState, Executor,
    FailureClass, IdentityRefresh, LogChunks, LogFrom, LogSourceRef, LogSourceState,
    MIN_DOCUMENT_STRING_BYTES,
};

mod concurrency;
pub use concurrency::{ConcurrencyPolicy, ReplacedWhile};

mod recent_runs;
pub use recent_runs::{HandStartedRun, PipelineRecentRun, PipelineRecentRuns};

mod retention_periods;
pub use retention_periods::{DueFiles, RetentionPeriods};

mod secret_inputs;
pub use secret_inputs::{NewSecretInput, SealedSecretInput, SecretInput, SecretInputStore};

mod tenant_scope;
pub use tenant_scope::TenantScope;

mod uploads;
pub use uploads::{
    Claim, Inserted, RunFileRoot, RunFileStore, SignedInVia, Upload, UploadOwner, UploadStore,
    UploadTotals, UPLOAD_SWEEP_GRACE_MS, UPLOAD_TTL_MS,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::delivery::RunCreationStore;
use crate::lease::{LeaderTerm, LeaseStore};
use crate::logstore::LogStore;
use crate::{
    Attempt, AttemptId, DbError, EventKind, FailureKind, OutboxId, OutboxMessage, RunGuard, RunId,
    RunIntervention, RunListFilter, RunService, RunStatus, RunSummary, ServiceStatus, StepId,
    StepRun, StepSpec, StepStatus, Timestamp,
};

/// The lease resource the scheduler's leader holds (ADR-0003).
pub const SCHEDULER_LEASE: &str = "scheduler";

/// What a claimed step launches with, committed in the claim's own fenced
/// transaction ([`StepStore::claim_ready_steps`], git-bug 0f29112): its next
/// Attempt, the events that journal it, and its launch intent(s).
#[derive(Debug, Clone)]
pub struct StepLaunch {
    pub attempt: Attempt,
    pub events: Vec<EventKind>,
    pub outbox: Vec<OutboxMessage>,
}

/// Builds the [`StepLaunch`] for one claimed step, given the step as the
/// claim locked it (its prior Attempts included).
pub type MintLaunch<'a> = &'a (dyn Fn(&StepRun) -> Result<StepLaunch, DbError> + Send + Sync);

/// One run's **cold-tier retention facts** for its Workspace Snapshots
/// (ADR-0061 s5 / ADR-0050).
///
/// The cold tier is bounded by **time**, and that bound is the only promise the
/// product makes about a Workspace Snapshot; the warm workspace service is
/// bounded by space and promises nothing (a miss there is slower, never wrong).
/// This carries the two facts a caller needs to state the promise honestly:
/// when the TTL clock started, and whether a human **pinned** the Run out of the
/// sweep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRetention {
    /// The Run is TERMINAL, so its snapshots are on the TTL clock at all. A
    /// non-terminal Run — including one suspended on a gate for weeks — is never
    /// GC-eligible regardless of age (ADR-0050), so its snapshots are promised
    /// unconditionally.
    pub terminal: bool,
    /// The Run's last transition — the instant the cold-tier TTL is measured
    /// from. Exactly the column [`RetentionStore::gc_workspace_roots`] compares against its
    /// cutoff, so a caller computing "expires at" agrees with the sweeper by
    /// construction rather than by coincidence.
    pub settled_at: Timestamp,
    /// When a human pinned this Run's Workspace Snapshots ("keep this Run's
    /// snapshots"), if pinned. A pin holds the **cold** tier open past its TTL
    /// and promises nothing about the warm tier.
    pub pinned_at: Option<Timestamp>,
    /// Who pinned it — the audit half of the pin (`None` only when auth is off).
    pub pinned_by: Option<String>,
}

/// A Run's status and the time of its last status change, as
/// [`RetentionStore::run_settlements`] reports it. For a terminal Run the time is when it
/// finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSettlement {
    pub run: RunId,
    pub status: RunStatus,
    /// The same column [`SnapshotRetention::settled_at`] and the retention
    /// sweeps read (`runs.updated_at`).
    pub settled_at: Timestamp,
}

/// What one window of [`RetentionStore::prune_sent_outbox`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutboxPrune {
    pub deleted: u64,
    /// The last message of the window, to go on after; `None` when no message
    /// after it can be old enough, by when they were written. A message dated
    /// after the store's own clock does not count for that.
    pub next: Option<OutboxId>,
}

/// Whether the **immutable Workspace Snapshot** a DAG edge names can still be
/// materialised (ADR-0061 s5).
///
/// The cold tier is time-bounded, so a snapshot the durable record still
/// references can legitimately be **gone** — and a Run reopened after its TTL
/// must degrade gracefully (widen its rerun upstream) rather than fail a Step
/// that could never have been provisioned. That decision belongs to the engine,
/// *before* dispatch, which is why the pure domain needs this one bit of truth
/// about the store behind a port.
///
/// A `bool` rather than a `Result` on purpose: only *proof of absence* may widen
/// a rerun. A transient store error is not proof, and treating it as one would
/// re-run a whole pipeline on a network blip — so an adapter reports `true`
/// (assume present) for anything that is not a definitive not-found, and the
/// executor's own input-missing fail-fast remains the backstop.
#[async_trait]
pub trait WorkspaceSnapshots: Send + Sync {
    /// Is the Workspace Snapshot rooted at `root` still materialisable?
    async fn snapshot_present(&self, root: &str) -> bool;

    /// The **blob hash** of the file at workspace-relative `path` inside the
    /// snapshot rooted at `root` (ADR-0065 s1: the cache key needs the hash,
    /// never the content — it is already in the tree entries). `Ok(None)` =
    /// the path is definitively absent from this snapshot (a directory, or
    /// not there at all); `Err` = the store could not answer (transient), and
    /// the caller must NOT treat that as absence — the cache-key resolution
    /// disables the cache for the attempt instead of mis-keying it.
    ///
    /// Deliberately a required method: a decorator that inherited a defaulted
    /// body would silently answer "absent" for an adapter that knows better
    /// (the defaulted-trait-method evidence-drop trap).
    async fn file_blob_hash(&self, root: &str, path: &str) -> Result<Option<String>, String>;
}

/// Durable state store: append-only event log, run/step state, an outbox for
/// exactly-once side effects, and a SKIP-LOCKED-style claim of ready work.
///
/// `Db` is the sum of fifteen sub-traits, mostly one per aggregate (Runs,
/// Steps, Gates, logs …); a few group what one caller needs, such as the
/// retention sweeps and the leases. They are facets of one store, all
/// implemented on one type (`PostgresDb`, and the in-memory fake), and the
/// engine holds `&dyn Db`. A sub-trait does not make its methods atomic
/// together: each method is as atomic as its own implementation, and some
/// run several statements outside one transaction.
///
/// A method that writes several aggregates belongs to the sub-trait of the
/// aggregate whose invariant it defends: [`StepStore::claim_ready_steps`]
/// also writes Attempts, events and outbox rows, and is a step claim.
/// Helpers several sub-traits share stay where they are: the Postgres
/// crate root's `insert_event`, `insert_outbox`, `cas_*`, `insert_attempt`
/// and `close_attempt_on`, and the fake's `*_locked` helpers.
///
/// Callers holding a concrete store bring every method into scope with
/// `use scarab_engine::stores::*;`.
pub trait Db:
    RunStore
    + RunFactStore
    + AdmissionStore
    + StepStore
    + EvidenceStore
    + GateStore
    + JournalStore
    + RetentionStore
    + CacheStore
    + RunCreationStore
    + LogStore
    + LeaseStore
    + UploadStore
    + RunFileStore
    + SecretInputStore
{
}

impl<
        T: ?Sized
            + RunStore
            + RunFactStore
            + AdmissionStore
            + StepStore
            + EvidenceStore
            + GateStore
            + JournalStore
            + RetentionStore
            + CacheStore
            + RunCreationStore
            + LogStore
            + LeaseStore
            + UploadStore
            + RunFileStore
            + SecretInputStore,
    > Db for T
{
}

/// Runs: each Run's status and guarded transitions, the run lists the API
/// reads, and the Run's shared services.
#[async_trait]
pub trait RunStore: Send + Sync {
    /// Create the durable [`RunService`] row for a shared service (ADR-0058),
    /// born in [`ServiceStatus::Starting`]. Idempotent on `{run, take, name}` —
    /// a re-create (crash resume, re-tick) is a no-op, never a second instance.
    ///
    /// With `leader`, fenced on it in this transaction (see [`LeaderTerm`]):
    /// the leader's service reconcile passes its term; a Rerun creating the
    /// next Take's rows passes `None`.
    async fn create_run_service(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        at: Timestamp,
    ) -> Result<(), DbError>;

    /// Update a shared service's lifecycle status (and, when launched, its
    /// executor handle) — the `starting → ready → running → torn-down | failed`
    /// transition. Last-writer-wins, except that a `TornDown` row stays
    /// `TornDown` (its handle is still recorded): the Run's terminal commit
    /// marks a service torn down before its unit is gone, and a launch or a
    /// readiness verdict that lands after it must not bring the row back.
    ///
    /// With `leader`, fenced on it in this transaction (see [`LeaderTerm`]).
    /// The leader's readiness verdicts pass its term: unconditional, a
    /// deposed leader's late `Failed` or `Ready` from a stale poll would
    /// overwrite its successor's. Non-leader teardowns of a settled or
    /// cancelled Run pass `None` (`TornDown` is the verdict every writer
    /// reaches there).
    async fn set_run_service(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        status: ServiceStatus,
        handle: Option<&str>,
    ) -> Result<(), DbError>;

    /// Record `handle`, the executor handle of the unit just launched for
    /// shared service `{run, take, name}`; `true` when its row is not
    /// terminal (`Starting`, `Ready` or `Running`) and neither is its Run.
    /// Otherwise the Run's ending (or a failure) came between the launch
    /// and this write, and the ending's teardown read no handle (or no row:
    /// one born after the ending is `Starting`) and passed over it: the
    /// handle is still recorded, and `teardown`, the unit's teardown
    /// intent, is enqueued in the same transaction, so the drain retries it
    /// until the unit is gone (git-bug 7f46a1a). `false` then, and when
    /// there is no such row.
    ///
    /// With `leader`, fenced on it in this transaction (see [`LeaderTerm`]).
    async fn record_service_handle(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        handle: &str,
        teardown: &OutboxMessage,
    ) -> Result<bool, DbError>;

    /// All shared-service instances of a run, across every Take, name-ordered
    /// then take-ordered. The scheduler folds these to find the current Take
    /// (`max(take)`), gate opt-in steps on readiness, and drive teardown.
    async fn run_services(&self, run: &RunId) -> Result<Vec<RunService>, DbError>;

    /// Current status of a run, or `None` if it does not exist.
    async fn run_status(&self, run: &RunId) -> Result<Option<RunStatus>, DbError>;

    /// How many times `run` has been reopened out of a terminal status (a
    /// rerun or retry of a settled run); `0` for a run never reopened, or
    /// unknown. The guarded run-status CAS bumps it in the same write that
    /// moves the run out of a terminal status
    /// ([`record_transition`](Self::record_transition),
    /// [`commit_run_transition`](Self::commit_run_transition)).
    ///
    /// Outbox idempotency keys are unique forever, so a status post that
    /// may recur on one run — the second `Succeeded` after a `Failed` rerun
    /// — is keyed to this generation (red team A7), and carries it, so the
    /// forge-status drainer can drop a redelivered post an older generation
    /// left behind (red team R2-E5). A run transition commits only against
    /// the generation its caller read ([`commit_run_transition`](Self::commit_run_transition)),
    /// so the generation a post names is the one its transition happened in.
    async fn run_reopen_generation(&self, run: &RunId) -> Result<u64, DbError>;

    /// Ids of all non-terminal runs — the work list a converged scheduler
    /// drives. A run still being created
    /// ([`begin_run_creation`]) is not in it.
    ///
    /// [`begin_run_creation`]: crate::stores::RunCreationStore::begin_run_creation
    async fn active_runs(&self) -> Result<Vec<RunId>, DbError>;

    /// The most recent runs (any status), newest first, capped at `limit` — the
    /// source for the `GET /v1/runs` list view.
    async fn list_runs(&self, limit: u32) -> Result<Vec<RunSummary>, DbError>;

    /// The most recent runs in `tenants`, newest first, capped at `limit` —
    /// `GET /v1/runs` (and `?org=`, the org page's counts) with the caller's
    /// readable tenants. The tenant filter is applied before the `limit`, so
    /// the page holds the newest runs the scope holds: Runs outside it never
    /// count toward the limit. An untenanted Run is listed only when the
    /// scope holds every tenant.
    async fn list_runs_in(
        &self,
        tenants: &crate::TenantScope,
        limit: u32,
    ) -> Result<Vec<RunSummary>, DbError>;

    /// The most recent runs for one tenant `(org, project)`, newest first, capped
    /// at `limit` — the source for a repo's `GET /v1/repos/{org}/{repo}/runs`
    /// history and the dashboard's per-repo pass/fail chart. `filter` narrows
    /// it by Environment and by the deploy marker (ADR-0074 §2), applied
    /// before the `limit`, so a page holds the newest *matching* runs.
    async fn list_runs_for_tenant(
        &self,
        org: &str,
        project: &str,
        filter: &RunListFilter,
        limit: u32,
    ) -> Result<Vec<RunSummary>, DbError>;

    /// For each pipeline of one tenant `(org, project)` that has Runs, its
    /// newest `runs` Runs, newest first. At most `pipelines` pipelines, by
    /// name, from the first one after `after` (empty: from the first); the cost follows those two numbers, not how many Runs the
    /// Project has, so a pipeline that last ran long ago is still found.
    async fn recent_runs_by_pipeline(
        &self,
        org: &str,
        project: &str,
        after: &str,
        pipelines: u32,
        runs: u32,
    ) -> Result<Vec<PipelineRecentRuns>, DbError>;

    /// The newest Runs of one tenant `(org, project)` that `actor` started by
    /// hand (trigger `manual`, the same handle), newest first.
    async fn runs_started_by_hand(
        &self,
        org: &str,
        project: &str,
        actor: &str,
        limit: u32,
    ) -> Result<Vec<HandStartedRun>, DbError>;

    /// The Projects of `org` whose Runs named `environment` — every Run
    /// carrying that deploy context, whatever its status — sorted.
    /// Read from Run history, so it names the Projects whose Pipeline YAML
    /// named the Environment, including ones no longer eligible for it.
    async fn projects_with_runs_in(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Vec<String>, DbError>;

    /// Move a run `from → to` on its status alone. For seeding a store in
    /// tests: it checks neither the reopen generation nor the intervention
    /// count, and writes no journal, so the engine never calls it. Every
    /// engine write of a Run's status goes through
    /// [`commit_run_transition`](Self::commit_run_transition) or
    /// [`commit_intervention`](Self::commit_intervention).
    async fn record_transition(
        &self,
        run: &RunId,
        from: RunStatus,
        to: RunStatus,
    ) -> Result<(), DbError>;

    /// What a writer must read of `run` before it decides to change the
    /// Run's status: its status, reopen generation and intervention count
    /// ([`RunGuard`]). `None` for an unknown run.
    async fn run_guard(&self, run: &RunId) -> Result<Option<RunGuard>, DbError>;

    /// The Runs whose commit status may stand on `commit`, a commit of `run`'s
    /// repository, the newest claim first (of two at one time, the larger
    /// Run id): at most `limit`, after `after`.
    ///
    /// They are the Runs of that commit in the same org, of the same Project
    /// or with the same recorded repository id
    /// ([`RunFactStore::run_repository_id`]: a renamed repository), and always
    /// `run` itself. A refused Run has no row: for it `commit`'s org and
    /// Project count, and the id their repository binding has. An id alone is not enough: two forges number
    /// their repositories apart. Left out are a Run a redelivery replaced, `run`
    /// included, and one still being created; a Run that failed while it was
    /// created is in. Which of them post under one status name is for the
    /// caller to tell.
    ///
    /// A Run claims when it is created, and again at each Rerun and Retry
    /// ([`InterventionWrite::ClaimStatusName`]). For a Run created by a server
    /// that did not store the claim, it is the time of its last request in the
    /// journal, else of its creation.
    ///
    /// [`InterventionWrite::ClaimStatusName`]: crate::InterventionWrite::ClaimStatusName
    async fn status_claims(
        &self,
        run: &RunId,
        commit: crate::ProjectCommit<'_>,
        after: Option<&crate::StatusClaim>,
        limit: u32,
    ) -> Result<Vec<crate::StatusClaim>, DbError>;

    /// One run transition as ONE commit (review correctness F4, the run-level
    /// residual of git-bug 586187a): the guarded `guard.status → to` CAS,
    /// which ALSO requires the run's [`reopen generation`](Self::run_reopen_generation)
    /// and intervention count still to be the ones in `guard` (git-bug
    /// 05a9dc5: a settle that read the Run before a Rerun committed loses,
    /// and so does a run cancelled, rerun and back in `from` in between, red
    /// team R2-E3's ABA at run grain), then, only if it won, every one of
    /// `events` and every one of `outbox` (each idempotent on its key, as
    /// [`enqueue_outbox`](JournalStore::enqueue_outbox)), in order. Into a
    /// terminal status it also marks each of the Run's shared services that
    /// is not terminal `TornDown` (git-bug 9e01721): a Retry then sees the
    /// Take's services gone, and the caller tears their units down after
    /// the commit. All of it lands or none of it does: a lost CAS is
    /// [`DbError::Conflict`] with nothing written; any later failure rolls
    /// the CAS back.
    ///
    /// The caller reads `guard` before every read its decision rests on.
    ///
    /// With `leader`, fenced on it in this transaction (see [`LeaderTerm`]):
    /// every run transition a scheduler leader leg makes passes its term
    /// (admission is decided against the in-flight caps, which only the
    /// leader may count on); API and non-leader paths pass `None`.
    async fn commit_run_transition(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        guard: &RunGuard,
        to: RunStatus,
        events: &[EventKind],
        outbox: &[OutboxMessage],
    ) -> Result<(), DbError>;

    /// Commit every write of `intervention` (a Rerun, a Retry, a cancel, or
    /// a Run ended with its Steps) in ONE transaction, in order, and add one
    /// to the Run's intervention count (git-bug 05a9dc5, 9e01721). It lands
    /// only while the Run still matches `intervention.guard` and each write's
    /// own precondition holds ([`InterventionWrite`](crate::InterventionWrite)); a miss is
    /// [`DbError::Conflict`] with nothing written, and the caller reads the
    /// guard again and plans again.
    ///
    /// Postgres locks the run row `FOR NO KEY UPDATE` (the foreign keys of
    /// `step_runs`, `run_services` and the rest take `KEY SHARE` on it, which
    /// that does not block), then the named Steps' rows in step id order,
    /// then writes the Attempts.
    ///
    /// With `leader`, fenced on it in this transaction (the scheduler's own
    /// cancels and Run endings); the API passes `None`.
    async fn commit_intervention(
        &self,
        leader: Option<&LeaderTerm>,
        intervention: &RunIntervention,
    ) -> Result<(), DbError>;

    /// Mark each of `run`'s shared services that is not terminal `TornDown`,
    /// only while the Run still matches `guard` and `guard.status` is
    /// terminal; returns the newest Take marked through (`None`: the Run
    /// moved since, and nothing was written). Every Take born after `guard`
    /// was read came with an intervention that changed its count, so the
    /// returned Take bounds the units the caller may tear down (git-bug
    /// 9e01721).
    async fn retire_run_services(
        &self,
        run: &RunId,
        guard: &RunGuard,
    ) -> Result<Option<i64>, DbError>;

    /// Current run counts by status token (ADR-0053 metrics gauge).
    async fn run_status_counts(&self) -> Result<Vec<(String, u64)>, DbError>;
}

/// A Run's facts, set when the Run is created and read for the rest of its
/// life: its compiled IR, parameters, event values, deploy context, tenant,
/// run number, origin, Pipeline and Headline.
#[async_trait]
pub trait RunFactStore: Send + Sync {
    /// Store the compiled Pipeline IR on a run so it is self-describing (the
    /// "what to run" travels with the run, surviving a control-plane upgrade —
    /// ADR-0022). Overwrites any prior value.
    async fn store_run_ir(&self, run: &RunId, ir: &serde_json::Value) -> Result<(), DbError>;

    /// The compiled IR stored on a run, or `None` if unset / the run is unknown.
    async fn run_ir(&self, run: &RunId) -> Result<Option<serde_json::Value>, DbError>;

    /// [`run_ir`](Self::run_ir) with the Run's org (the first half of
    /// [`run_tenant`](Self::run_tenant), `None` for a Run of no repository),
    /// in one read of the Run's row.
    async fn run_ir_and_org(
        &self,
        run: &RunId,
    ) -> Result<Option<(serde_json::Value, Option<String>)>, DbError>;

    /// Record a run's **resolved launch parameters** (ADR-0043) — the fully
    /// typed `name → value` map produced by
    /// `scarab_pipeline::params::resolve_params` at creation. Frozen for the life
    /// of the run so a re-launched step re-derives byte-identical interpolation
    /// (restart determinism, ADR-0027). Overwrites any prior value.
    async fn set_run_params(
        &self,
        run: &RunId,
        params: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError>;

    /// A run's resolved launch parameters, or an empty map if it has none (or the
    /// run is unknown).
    async fn run_params(
        &self,
        run: &RunId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError>;

    /// Record the `event` values a Run's templates may read (ADR-0076 §9):
    /// the trigger's allowlisted fields that passed their check, fixed when
    /// the Run is created so every launch, rerun and retry renders the same
    /// values. Overwrites any prior value.
    async fn set_run_event_facts(
        &self,
        run: &RunId,
        facts: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), DbError>;

    /// A Run's stored `event` values, or an empty map if it has none (a Run
    /// created before they were stored, or an unknown Run).
    async fn run_event_facts(
        &self,
        run: &RunId,
    ) -> Result<serde_json::Map<String, serde_json::Value>, DbError>;

    /// Record a run's **deploy context** (ADR-0037) — set once at creation for a
    /// run whose pipeline declared an `environment:`. Lets gate-approval-time
    /// admission look up the environment's protection rules directly.
    async fn set_run_deploy_context(
        &self,
        run: &RunId,
        ctx: &crate::DeployContext,
    ) -> Result<(), DbError>;

    /// A run's deploy context, or `None` for an ordinary (non-deploy) run.
    async fn run_deploy_context(
        &self,
        run: &RunId,
    ) -> Result<Option<crate::DeployContext>, DbError>;

    /// Mark a run a **deploy Run** (ADR-0074 §2) — set once at creation when
    /// its pipeline or a Step is marked `deploy: true`. `steps` are the marked
    /// Steps (empty when only the pipeline is marked). A
    /// display/filter marker, and a marked Step whose output expired is not run
    /// again for that alone; nothing else schedules on it.
    async fn mark_deploy_run(&self, run: &RunId, steps: &[StepId]) -> Result<(), DbError>;

    /// The Steps of a run marked `deploy: true`; empty for an unmarked run.
    async fn deploy_steps_of_run(&self, run: &RunId) -> Result<Vec<StepId>, DbError>;

    /// Stamp the run's owning tenant `(org, project)` (ADR-0049): resolved
    /// from the trigger's repo at creation; untenanted runs (inline dev
    /// submissions) never call this and stay visible to global roles only.
    /// `org` and `project` are the repository's owner and name on the forge.
    /// The same write records the forge's id of that repository, as its
    /// binding has it then ([`Self::run_repository_id`]).
    async fn set_run_tenant(&self, run: &RunId, org: &str, project: &str) -> Result<(), DbError>;

    /// The run's owning tenant, if stamped.
    async fn run_tenant(&self, run: &RunId) -> Result<Option<(String, String)>, DbError>;

    /// The forge's id of the repository the Run was created from, recorded by
    /// [`Self::set_run_tenant`] and never changed after. `None` when the
    /// repository's binding recorded none then, when the Run has no
    /// repository, and for a Run from before migration 0167.
    async fn run_repository_id(&self, run: &RunId) -> Result<Option<u64>, DbError>;

    /// [`Self::run_tenant`] for many runs in one round trip: each stamped run
    /// maps to its `(org, project)`; an unknown or unstamped run is absent. For
    /// a read that annotates a list, where one query per run grows with
    /// history.
    async fn run_tenants(
        &self,
        runs: &[RunId],
    ) -> Result<std::collections::HashMap<RunId, (String, String)>, DbError>;

    /// Allocate and stamp this run's **per-repo run number** (ADR-0057
    /// amendment), returning the assigned `#N`. Called once, right after the
    /// tenant is known (that is where `(org, project)` first exist). Backed by a
    /// per-repo counter bumped atomically, so concurrent creations for the same
    /// repo get distinct, monotonic numbers. Untenanted inline runs never call
    /// this and keep a `None` number.
    ///
    /// Idempotent: a Run that already has a number gets that number back and
    /// the counter is not bumped. The counter and the Run's number are written
    /// together or not at all, so a failed call may leave a gap in the repo's
    /// numbers but never moves the counter without numbering the Run. A Run that
    /// does not exist is an error and bumps nothing.
    async fn allocate_run_number(
        &self,
        run: &RunId,
        org: &str,
        project: &str,
    ) -> Result<i64, DbError>;

    /// The run's per-repo run number, if allocated. Read by the run-detail view;
    /// the runs list reads it off the summary row instead.
    async fn run_number(&self, run: &RunId) -> Result<Option<i64>, DbError>;

    /// Stamp the run's **origin** — the trigger facts it was born from, resolved
    /// from the normalized `Event` at creation (beside the tenant stamp). Passed
    /// as discrete, independently-nullable values (never a bundle): `trigger_kind`
    /// is always known; `actor`/`git_ref`/`sha`/`pr_number`/`pr_base`/`pr_head`
    /// are `None` for the trigger kinds that lack them (a cron run has no
    /// actor/ref/sha; only a PR has a number, a base and a head branch). Surfaced
    /// by the runs list; carries no scheduling authority.
    #[allow(clippy::too_many_arguments)]
    async fn set_run_origin(
        &self,
        run: &RunId,
        trigger_kind: &str,
        actor: Option<&str>,
        git_ref: Option<&str>,
        sha: Option<&str>,
        pr_number: Option<i64>,
        pr_base: Option<&str>,
        pr_head: Option<&str>,
    ) -> Result<(), DbError>;

    /// The run's PR **base** branch (`origin_pr_base`, ADR-0057), if stamped. A
    /// discrete origin fact for the run-detail `base ← head` display; the runs
    /// list reads it off the summary row instead.
    async fn run_pr_base(&self, run: &RunId) -> Result<Option<String>, DbError>;

    /// The run's PR **head** branch (`origin_pr_head`), if stamped: the
    /// run-detail side of the `head → base` display; the runs list reads it
    /// off the summary row instead.
    async fn run_pr_head(&self, run: &RunId) -> Result<Option<String>, DbError>;

    /// Stamp the bare name of the pipeline this run executed (the `.scarab`
    /// selection), for display on the runs list + run detail. Set at creation
    /// for trigger/dispatch runs; inline runs never call it.
    async fn set_run_pipeline(&self, run: &RunId, pipeline: &str) -> Result<(), DbError>;

    /// The run's pipeline name, if stamped.
    async fn run_pipeline(&self, run: &RunId) -> Result<Option<String>, DbError>;

    /// Record the Pipeline file the run was created from: its path, the YAML
    /// as read, and the commit it was read at. Set at creation for trigger,
    /// dispatch, cron and follow-up runs; inline runs never call it.
    async fn set_run_pipeline_source(
        &self,
        run: &RunId,
        source: &crate::RunPipelineSource,
    ) -> Result<(), DbError>;

    /// The Pipeline file the run was created from, or `None` for an inline
    /// run, a run created before it was recorded, or an unknown run.
    async fn run_pipeline_source(
        &self,
        run: &RunId,
    ) -> Result<Option<crate::RunPipelineSource>, DbError>;

    /// Stamp the run **Headline** (ADR-0057) — the one human line that says what
    /// this run is about (a push's commit subject; later a PR title / dispatch
    /// reason), already subject-only + capped by the caller. Display/audit only,
    /// never load-bearing. Set at creation for triggers that carry a headline.
    async fn set_run_trigger_title(&self, run: &RunId, title: &str) -> Result<(), DbError>;

    /// The run's Headline, if stamped.
    async fn run_trigger_title(&self, run: &RunId) -> Result<Option<String>, DbError>;

    /// Stamp how the Run's start arrived when a PrincipalToken made it
    /// (ADR-0086 §6): the dispatch or inline creation's DelegationTrail. Set
    /// once at creation; a Run started from a session or by the forge has none.
    async fn set_run_origin_via(
        &self,
        run: &RunId,
        via: &crate::DelegationTrail,
    ) -> Result<(), DbError>;

    /// The DelegationTrail the Run's start recorded, if any.
    async fn run_origin_via(&self, run: &RunId) -> Result<Option<crate::DelegationTrail>, DbError>;
}

/// Admission (ADR-0011, ADR-0032): concurrency groups and their slots,
/// supersede keys, and the project, priority and counts per-project
/// fairness reads.
#[async_trait]
pub trait AdmissionStore: Send + Sync {
    /// Assign a run to a named concurrency group with a policy (ADR-0011, 0032).
    async fn set_run_concurrency(
        &self,
        run: &RunId,
        group: &str,
        policy: ConcurrencyPolicy,
    ) -> Result<(), DbError>;

    /// A run's concurrency group + policy, if it belongs to one.
    async fn run_concurrency(
        &self,
        run: &RunId,
    ) -> Result<Option<(String, ConcurrencyPolicy)>, DbError>;

    /// Atomically try to take `group`'s single slot for `run`. Returns `None`
    /// when `run` now holds the slot (freshly, or it already did, or the prior
    /// holder gave it up), or `Some(holder)` when a *different* run keeps it.
    /// The atomicity is what serializes a concurrency group across replicas
    /// (ADR-0011).
    ///
    /// A holder keeps the slot while it is active. After it ends, one stored
    /// as `queue` or `replace-waiting` keeps it while a teardown of its step
    /// Pods ([`STEP_TEARDOWNS`](crate::STEP_TEARDOWNS)) is pending: neither
    /// dispatched (the Pods are gone) nor dead-lettered (the teardown gave
    /// up). One stored as `cancel-in-progress` gives it up at once. The
    /// holder's stored policy decides, never `run`'s.
    ///
    /// Cost: one lookup of the holder by primary key, and, only when it has
    /// ended and queues, one read of its pending teardowns. That read's
    /// condition holds the predicate of the outbox's partial index, which is
    /// only that a row is not dispatched: it reads the pending rows and the
    /// dead-lettered ones, as each drain's claim does, and never the
    /// dispatched ones.
    ///
    /// Leader-only (git-bug aaf4e3e): fenced on `leader` in its own
    /// transaction, like [`claim_ready_steps`](StepStore::claim_ready_steps).
    async fn acquire_slot(
        &self,
        leader: &LeaderTerm,
        group: &str,
        run: &RunId,
    ) -> Result<Option<RunId>, DbError>;

    /// Release `group`'s slot if `run` holds it and, by the rule of
    /// [`acquire_slot`](Self::acquire_slot), no longer keeps it, letting a
    /// queued run acquire. An active run keeps its slot, and so does an ended
    /// one whose step Pods are still being torn down: `acquire_slot` passes
    /// that slot on once they are gone.
    async fn release_slot(&self, group: &str, run: &RunId) -> Result<(), DbError>;

    /// Set a run's supersede key `(repo, ref, pipeline)` — the group within which
    /// a newer run auto-cancels older in-flight ones (ADR-0011, 0032). Absent for
    /// deploy pipelines, which are never auto-cancelled.
    async fn set_supersede_key(&self, run: &RunId, key: &str) -> Result<(), DbError>;

    /// The non-terminal runs that `run` supersedes: those sharing its supersede
    /// key but created earlier. Empty if `run` has no key (newest-wins is opt-in
    /// per run).
    async fn superseded_by(&self, run: &RunId) -> Result<Vec<RunId>, DbError>;

    /// Record that `by` took `run`'s place: the scheduler cancels `run`
    /// because `by` started (newest-wins, or a `cancel-in-progress` group).
    /// Written before the cancel, so a crash between the two leaves the mark
    /// for the next pass to cancel under; the runs list shows it only once
    /// `run` is `Cancelled`. Keeps the first mark. A reopen (a move out of a
    /// terminal status) clears it in the same write, so a later cancel or
    /// supersede records afresh.
    async fn set_run_superseded_by(&self, run: &RunId, by: &RunId) -> Result<(), DbError>;

    /// Remove the mark [`set_run_superseded_by`](Self::set_run_superseded_by)
    /// wrote, and where the Run was stopped, if it still names `by`: the
    /// cancel it was written for did not cancel `run` (it had ended, a person
    /// cancelled it first, or it reached its commit point).
    async fn clear_run_superseded_by(&self, run: &RunId, by: &RunId) -> Result<(), DbError>;

    /// Store the ids of the gates and Steps that are `run`'s commit point
    /// (ADR-0092 §2), and when its trigger arrived (what orders the Runs of
    /// its group; `None`: now, on the store's clock, which is the clock a
    /// delivery's arrival is on), for a Run whose policy is
    /// `replace-waiting`. Written once, at creation.
    async fn set_run_commit_points(
        &self,
        run: &RunId,
        points: &[StepId],
        arrived_at: Option<Timestamp>,
    ) -> Result<(), DbError>;

    /// `run`'s commit point as creation stored it; `None` for a Run stored
    /// without one, which is never replaceable.
    async fn run_commit_points(&self, run: &RunId) -> Result<Option<Vec<StepId>>, DbError>;

    /// The non-terminal Runs `run` may replace (ADR-0092 §1), oldest first:
    /// Runs of its concurrency group that arrived before it (then, for one
    /// arrival time, were created before it) whose stored policy,
    /// like `run`'s, is `replace-waiting`, that carry the same Environment
    /// as `run` (name and id, or none), that are deploy Runs exactly when
    /// `run` is, that no person reopened, and whose
    /// Environment does not refuse it. Empty unless `run` holds the policy.
    /// A Run still being created is included, for the caller to wait for.
    /// Whether each has reached its commit point is the caller's to check,
    /// on the read it plans the cancel from.
    async fn replaceable_by(&self, run: &RunId) -> Result<Vec<RunId>, DbError>;

    /// Mark `run` replaced by `by` (ADR-0092), with where it was stopped
    /// (`None` for a Run with no commit point, which deployed nothing to be
    /// stopped before), before the cancel commits. Unlike
    /// [`set_run_superseded_by`](Self::set_run_superseded_by) it replaces a
    /// mark already there, while `run` has not ended: on a Run still running
    /// any mark is one a cancel did not follow. Cleared by
    /// [`clear_run_superseded_by`](Self::clear_run_superseded_by).
    async fn mark_run_replaced(
        &self,
        run: &RunId,
        by: &RunId,
        stage: Option<ReplacedWhile>,
    ) -> Result<(), DbError>;

    /// Set a run's `project` (for per-project fairness) and admission `priority`
    /// (higher admits first) — ADR-0011, 0032.
    async fn set_run_scheduling(
        &self,
        run: &RunId,
        project: &str,
        priority: i32,
    ) -> Result<(), DbError>;

    /// A run's project, if set.
    async fn run_project(&self, run: &RunId) -> Result<Option<String>, DbError>;

    /// How many runs are in-flight (started, not terminal). With `project`,
    /// scoped to that project (fairness cap); without, the global count
    /// (backpressure).
    async fn count_in_flight_runs(&self, project: Option<&str>) -> Result<u32, DbError>;

    /// How many of `project`'s runs are `Running` (the per-project cap). A
    /// `Suspended` run, waiting on a gate, holds no Pods and is not counted:
    /// runs waiting for approval must not stop the project's other runs.
    async fn count_running_runs(&self, project: &str) -> Result<u32, DbError>;
}

/// Steps and their Attempts: creation, the leader's claim of ready steps,
/// promotion, guarded status transitions, and each Attempt's launch,
/// handle, outcome and failure.
#[async_trait]
pub trait StepStore: Send + Sync {
    /// Atomically claim up to `limit` ready steps for this worker, using a
    /// `SELECT … FOR UPDATE SKIP LOCKED`-style claim so replicas don't collide,
    /// and launch each: `mint` builds its [`StepLaunch`], whose Attempt,
    /// events and outbox rows commit in the SAME transaction as the
    /// `ready → running` flip (git-bug 0f29112). No step is ever `Running`
    /// without its Attempt and launch intent: a leader deposed or stopped
    /// around the claim leaves the steps `Ready` or fully launched. A `mint`
    /// error rolls the whole claim back. Returns the claimed steps as the
    /// claim found them (Attempts before this launch's).
    ///
    /// Leader-only, fenced on `leader` in this transaction (see
    /// [`LeaderTerm`]).
    async fn claim_ready_steps(
        &self,
        leader: &LeaderTerm,
        limit: u32,
        mint: MintLaunch<'_>,
    ) -> Result<Vec<StepRun>, DbError>;

    /// Create a step projection in `Pending`, storing its durable launch `spec`
    /// and its `needs` (dependency in-edges) for dependency-aware admission.
    /// The store mints the step's key ([`StepRun::key`]): random, unique
    /// within the run, and kept for the life of the row.
    async fn create_step_run(
        &self,
        run: &RunId,
        step: &StepId,
        spec: Option<&StepSpec>,
        needs: &[StepId],
        at: Timestamp,
    ) -> Result<(), DbError>;

    /// Admission's promotion of one step (ADR-0027): record the input
    /// `signature` it will consume ([`set_step_input`](EvidenceStore::set_step_input))
    /// and move it `Pending → Ready`, with `events`, as ONE commit. A step no
    /// longer `Pending` is a [`DbError::Conflict`] with nothing written — the
    /// signature never lands without the promotion it belongs to. So is an
    /// intervention count that is no longer `rearm_seq`, the one read with
    /// the steps ([`steps_with_rearm_seq`](Self::steps_with_rearm_seq)): a
    /// Rerun or Retry that found the step already `Pending` leaves its status
    /// alone and re-arms what it needs, so the status cannot show it.
    ///
    /// Leader-only, fenced on `leader` in this transaction (see
    /// [`LeaderTerm`]): a deposed leader's late write could otherwise
    /// overwrite the signature a step really consumed, and a later
    /// skip-if-unchanged would compare against the wrong one.
    async fn promote_step(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        signature: &str,
        events: &[EventKind],
    ) -> Result<(), DbError>;

    /// Admission's skip of one re-armed step whose inputs are unchanged
    /// (ADR-0027): `Pending → Succeeded` with `events`, as ONE commit, only
    /// while the step's stored input signature is still `signature`, the one
    /// admission compared. A Rerun that named the step since cleared it, so
    /// the skip is a [`DbError::Conflict`] with nothing written and the step
    /// runs (git-bug 05a9dc5). A Rerun of a step it needs keeps this step's
    /// signature, so the intervention count must also still be `rearm_seq`,
    /// as in [`promote_step`](Self::promote_step).
    ///
    /// Leader-only, fenced on `leader` in this transaction.
    async fn skip_unchanged_step(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        signature: &str,
        events: &[EventKind],
    ) -> Result<(), DbError>;

    /// All step projections of a run (with their attempts) — the DAG snapshot
    /// the scheduler folds to decide admission and completion.
    async fn steps_of_run(&self, run: &RunId) -> Result<Vec<StepRun>, DbError>;

    /// [`steps_of_run`](Self::steps_of_run) with the Run's intervention count
    /// ([`RunGuard::rearm_seq`]) from the same snapshot: what an admission
    /// pass decides from. Each step it then moves names the count, and a
    /// Rerun, Retry or cancel committed since makes that move a
    /// [`DbError::Conflict`]: the next pass decides again.
    ///
    /// Cost per pass: no query more than `steps_of_run`, whose statement
    /// also reads the Run's row by its primary key, and none for a step that
    /// stays where it is. Each step that moves
    /// ([`promote_step`](Self::promote_step),
    /// [`skip_unchanged_step`](Self::skip_unchanged_step), or
    /// [`commit_step_transition`](Self::commit_step_transition) with a count)
    /// adds one primary-key read, which holds the Run's row `FOR SHARE`
    /// until that move commits. The lock order is the Run's row before the
    /// step's, as [`commit_intervention`](RunStore::commit_intervention)
    /// takes them.
    ///
    /// The count is 0 for a run with no steps.
    async fn steps_with_rearm_seq(&self, run: &RunId) -> Result<(u64, Vec<StepRun>), DbError>;

    /// The key of `step` of `run` ([`StepRun::key`]), or `None` for an
    /// unknown step.
    async fn step_key(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError>;

    /// The step of `run` whose key is `key`, or `None` when no step of that
    /// run has it. A key of another run's step is `None`.
    async fn step_by_key(&self, run: &RunId, key: &str) -> Result<Option<StepId>, DbError>;

    /// [`Self::steps_of_run`] for many runs in a fixed number of round trips
    /// (review fit-F8 / safety S9): each run with steps maps to exactly what
    /// `steps_of_run` returns for it; a run with none (or unknown) is absent.
    /// For a read that annotates a list — the polled run lists' waiting gates
    /// — where one query per run grows with the page.
    async fn steps_of_runs(
        &self,
        runs: &[RunId],
    ) -> Result<std::collections::HashMap<RunId, Vec<StepRun>>, DbError>;

    /// The durable launch spec for a step, or `None` if unset. Stored at run
    /// creation so a resumed run can re-launch the same step after a crash.
    /// [`StepSpec::org`] and [`StepSpec::project`] are the Run's, read with it.
    async fn step_spec(&self, run: &RunId, step: &StepId) -> Result<Option<StepSpec>, DbError>;

    /// Record a step status transition (guarded by optimistic concurrency on
    /// `from`, so a duplicate/stale writer is rejected rather than double-applied).
    async fn record_step_transition(
        &self,
        run: &RunId,
        step: &StepId,
        from: StepStatus,
        to: StepStatus,
    ) -> Result<(), DbError>;

    /// One step transition as ONE commit (git-bug 586187a): the guarded
    /// `from → to` CAS (exactly [`record_step_transition`](Self::record_step_transition),
    /// plus the `frontier` requirement on the step's latest Attempt and, when
    /// `rearm_seq` is given, that the Run's intervention count is still it),
    /// then —
    /// only if it won — `stamp` on its Attempt, every one of `events`, in
    /// order, and every one of `outbox` (each idempotent on its key, as
    /// [`enqueue_outbox`](JournalStore::enqueue_outbox)). The outbox carries the
    /// attempt-scoped teardown intent a cancel or a supersession owes the
    /// unit this transition abandons (red team A3/A6, R2-E1): written in a
    /// separate, earlier commit, an intent could outlive a transition that
    /// then failed — and kill a live attempt of a Run nobody cancelled. All
    /// of it lands or none of it does:
    ///
    /// - the step is no longer in `from`, its latest Attempt is not what
    ///   `frontier` names, or the count moved → [`DbError::Conflict`],
    ///   nothing written (the duplicate/stale finalizer writes no events);
    /// - any later write fails → an error, and the CAS rolls back with it: the
    ///   step stays in `from` for the caller's re-drive.
    ///
    /// The separate CAS-then-append it replaces could crash in between and
    /// leave a terminal step with no journal entry — and no re-drive could
    /// ever write one, because its CAS now conflicts.
    ///
    /// Admission passes the count it read with the steps
    /// ([`steps_with_rearm_seq`](Self::steps_with_rearm_seq)): it moves
    /// `Pending` steps, which a Rerun may leave `Pending`. A finish passes
    /// `None`: it names the Attempt, which a Rerun moves, and takes no lock
    /// on the Run's row.
    #[allow(clippy::too_many_arguments)]
    async fn commit_step_transition(
        &self,
        run: &RunId,
        step: &StepId,
        from: StepStatus,
        to: StepStatus,
        frontier: crate::AttemptFrontier<'_>,
        rearm_seq: Option<u64>,
        stamp: Option<(&AttemptId, &crate::AttemptStamp)>,
        events: &[EventKind],
        outbox: &[OutboxMessage],
    ) -> Result<(), DbError>;

    /// Write how `step`'s `skip_when` decided its reach (ADR-0094 §1), in
    /// ONE transaction: nothing written, and `false`, unless the Run's
    /// intervention count is still `rearm_seq` (a Rerun, Retry or cancel
    /// committed since the decision's reads wins), the step is `Pending`,
    /// and its latest Attempt is still `frontier` (a wait opened or a launch
    /// claimed since is a miss). Then the step moves `Pending → to` (`to ==
    /// Pending` moves nothing: a decision that did not skip) and `events`
    /// are appended in order. `true` when it was written.
    ///
    /// Leader-only: fenced on `leader` in its own transaction.
    #[allow(clippy::too_many_arguments)] // the decision, its guard and its fence
    async fn decide_skip_when(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        frontier: Option<&AttemptId>,
        to: StepStatus,
        events: &[EventKind],
    ) -> Result<bool, DbError>;

    /// Persist an attempt (idempotent on its id — restart-safe). Serialized
    /// against [`commit_step_transition`](Self::commit_step_transition) on the
    /// same step (Postgres: it holds the step row `FOR SHARE`), so a
    /// transition's [`AttemptFrontier`](crate::AttemptFrontier) check never
    /// misses an Attempt minted concurrently with its commit.
    async fn record_attempt(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &Attempt,
    ) -> Result<(), DbError>;

    /// All attempts of a step, in start order — the retry loop's budget source
    /// (ADR-0047: every retry consumes the attempt budget).
    async fn attempts_of_step(&self, run: &RunId, step: &StepId) -> Result<Vec<Attempt>, DbError>;

    /// Record the executor handle an attempt was launched with — the durable
    /// "launch happened" marker (ADR-0047). Its presence turns a later missing
    /// backend object into `Lost` (assertion-gated retry on a NEW fence)
    /// instead of a blind same-fence relaunch, which would make a zombie and a
    /// retry indistinguishable.
    async fn set_attempt_handle(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        handle: &str,
    ) -> Result<(), DbError>;

    /// The stored launch handle of an attempt, or `None` if that attempt was
    /// never observed launching (crash before the marker → safe to launch:
    /// the deterministic fence makes it create-or-adopt).
    async fn attempt_handle(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<String>, DbError>;

    /// Record that the attempt's step process was first seen running at `at`
    /// (git-bug cfb5edb). The first write wins; later calls change nothing.
    /// Returns the stored time.
    async fn mark_attempt_execution_started(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        at: Timestamp,
    ) -> Result<Timestamp, DbError>;

    /// When the attempt's step process was first seen running, or `None`
    /// when it has not been yet (or the attempt predates the record).
    async fn attempt_execution_started(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<Timestamp>, DbError>;

    /// Record the classified failure on a finished attempt (ADR-0047). Also
    /// stamps the attempt's [`AttemptOutcome::Failed`] outcome, so `failure` and
    /// `outcome` never diverge. `detail` is the executor's human-readable cause
    /// when it reported one (ticket 4cf03d7) — persisted alongside the class so
    /// an operator sees WHY, not just which retry policy applied; `None` writes
    /// NULL (the class alone is the whole story). `exit_code` is the
    /// process's non-zero exit, when the backend reported it; `None` keeps
    /// the one already recorded.
    ///
    /// [`AttemptOutcome::Failed`]: crate::AttemptOutcome::Failed
    async fn set_attempt_failure(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        failure: FailureKind,
        detail: Option<&str>,
        exit_code: Option<i32>,
    ) -> Result<(), DbError>;

    /// Record the terminal (or in-flight) [`AttemptOutcome`] on an attempt
    /// (ADR-0056 amendment) — the non-failure outcomes (`Succeeded`,
    /// `Superseded`, `Cancelled`) that [`set_attempt_failure`](Self::set_attempt_failure)
    /// does not cover. `Failed` is recorded through `set_attempt_failure` (which
    /// also carries the classification).
    ///
    /// [`AttemptOutcome`]: crate::AttemptOutcome
    async fn set_attempt_outcome(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        outcome: crate::AttemptOutcome,
    ) -> Result<(), DbError>;

    /// Close `attempt` with `outcome` only while it is still `Running`, and
    /// then (same transaction) append `event` when given. Returns whether it
    /// was closed: `false` means someone else already ended it (a concurrent
    /// resolve, supersede or cancel), and `event` was NOT appended.
    async fn close_running_attempt(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        outcome: crate::AttemptOutcome,
        event: Option<&EventKind>,
    ) -> Result<bool, DbError>;
}

/// Evidence (ADR-0056): what each step and Attempt produced and consumed —
/// its output snapshot, named results, consumed upstream Attempts, input
/// signature and inputs, and published artifacts.
#[async_trait]
pub trait EvidenceStore: Send + Sync {
    /// Record the output workspace snapshot (CAS merkle-root hash) a step
    /// produced, so a dependent can materialize it as input (workspace flows
    /// along `needs` edges — ADR-0029). Attempt-grain evidence (ADR-0056):
    /// writes the attempt's own immutable copy AND the step's latest-evidence
    /// denormalization (what dependents consume) atomically, stamping which
    /// attempt the denormalized row came from.
    ///
    /// **Two coordinates, ADR-0061 s8.** `snapshot` is *where the bytes are* —
    /// the address a dependent materializes. `identity` is *what the bytes are* —
    /// the mtime-free merkle fold that restart invalidation compares
    /// (`Executor::output_identity`). `None` for a backend that cannot compute
    /// one; readers then fall back to the root.
    ///
    /// (There used to be a third coordinate, `durability` — ADR-0064 s2's
    /// per-attempt tier stamp. ADR-0067 part 4 made every successful drain
    /// durable by construction, so the stamp became a constant and the column
    /// was dropped rather than kept as ceremony.)
    async fn set_step_output(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        snapshot: &str,
        identity: Option<&str>,
    ) -> Result<(), DbError>;

    /// The output workspace snapshot a step produced, or `None` if it has not
    /// produced one (or the step is unknown). This is the hot-path
    /// latest-evidence read (workspace inheritance); per-attempt history is
    /// [`attempt_output`](Self::attempt_output).
    async fn step_output(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError>;

    /// The **content identity** of that snapshot (ADR-0061 s8), or `None` if the
    /// step produced no workspace or the producing backend recorded no identity
    /// (a pre-0061-s8 row). Latest-evidence read, beside
    /// [`step_output`](Self::step_output).
    ///
    /// A caller comparing snapshots for sameness must use this **falling back to
    /// the root**, never one or the other alone: the fallback is what keeps an old
    /// row safe (it cascades where it might have skipped), and using the root when
    /// an identity exists is the bug `945b1f4` records.
    async fn step_output_identity(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<String>, DbError>;

    /// A single attempt's output workspace snapshot (ADR-0056) — the evidence
    /// a Take view reads; never overwritten by a later attempt.
    async fn attempt_output(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<String>, DbError>;

    /// Record a step's **named results** (ADR-0041) — the typed `name → value`
    /// map it emitted via the results channel (ADR-0008), captured under the
    /// fence. Attempt-grain evidence (ADR-0056): writes the attempt's own
    /// immutable copy AND the step's latest-evidence denormalization (what
    /// `${{ outputs.<step>.<name> }}` reads) atomically, stamping which
    /// attempt the denormalized row came from.
    async fn set_step_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        results: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError>;

    /// [`set_step_results`](Self::set_step_results) for results that arrive
    /// from OUTSIDE the engine — the k8s results-egress sidecar's POST
    /// (ADR-0042) — written only while `attempt` is the step's **frontier**
    /// (its latest Attempt) and the step is still `Running`: the window in
    /// which the engine has not yet read them. Otherwise
    /// [`DbError::Conflict`], nothing written (review safety S1): a POST that
    /// lands after the verdict was released — the drain bound of git-bug
    /// f02588d can release it while the sidecar still retries — or from a
    /// superseded attempt would overwrite results dependents already
    /// consumed. The check and the write are one commit.
    async fn ingest_attempt_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        results: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError>;

    /// A step's named results, or an empty map if it emitted none (or is unknown).
    /// Latest-evidence read; per-attempt history is [`attempt_results`](Self::attempt_results).
    async fn step_results(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError>;

    /// A single attempt's named results (ADR-0056) — empty if that attempt
    /// emitted none. Never overwritten by a later attempt.
    async fn attempt_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError>;

    /// Which attempt produced the step's current latest-evidence row (the
    /// stamp written by `set_step_output`/`set_step_results`), or `None` if
    /// the step has produced no evidence yet. The consumption-provenance
    /// source (ADR-0056): read at a dependent's launch instant.
    async fn step_evidence_attempt(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<AttemptId>, DbError>;

    /// Record which upstream attempts this attempt consumed at launch
    /// (ADR-0056): a map `upstream step id → attempt id`, stamped once when
    /// the launch spec is resolved. Recorded, not inferred — after a mid-run
    /// restart the run is a patchwork of attempt generations, and this is the
    /// durable fact of which generation each step actually built on.
    async fn set_attempt_consumed(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        consumed: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), DbError>;

    /// The consumption map recorded at an attempt's launch, or empty if none
    /// was recorded (no upstream evidence existed, or a pre-ADR-0056 row).
    async fn attempt_consumed(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<std::collections::BTreeMap<String, String>, DbError>;

    /// Record the ordered upstream steps behind this attempt's workspace
    /// input roots, as resolved at LAUNCH ([`crate::workspace_input_steps`]
    /// — the index space of the fetcher's root list). Overwrites: a
    /// re-driven launch re-resolves, and the last write is what launched.
    /// Settle resolves a collision sample's root indices against it (git-bug
    /// b6b8510), never against a settle-time re-derivation.
    async fn set_attempt_workspace_input_steps(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        steps: &[StepId],
    ) -> Result<(), DbError>;

    /// The list [`set_attempt_workspace_input_steps`](Self::set_attempt_workspace_input_steps)
    /// recorded, or `None` if none was (no workspace inputs, or an attempt
    /// launched before the column existed).
    async fn attempt_workspace_input_steps(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<Vec<StepId>>, DbError>;

    /// Record (or clear, with `None`) the **input signature** a step consumed on
    /// the attempt that is about to run — a deterministic digest of its `needs`'
    /// output snapshots (see `input_signature`). On a restart, comparing a
    /// re-armed step's recomputed signature to this stored one is what lets an
    /// unchanged descendant be skipped rather than re-run (ADR-0027). Clearing it
    /// (`None`) forces the step to re-run — used for the explicit restart target.
    async fn set_step_input(
        &self,
        run: &RunId,
        step: &StepId,
        signature: Option<&str>,
    ) -> Result<(), DbError>;

    /// The input signature a step consumed on its last run, or `None` if it has
    /// not run (or was cleared to force a re-run, or the step is unknown).
    async fn step_input(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError>;

    /// Record a step's **explicit input workspaces** — the subset of its `needs`
    /// whose output it consumes (ADR-0007). Absent (never set) means implicit-by-
    /// default (all needs). Used to compute a precise skip-if-unchanged signature.
    async fn set_step_inputs(
        &self,
        run: &RunId,
        step: &StepId,
        inputs: &[StepId],
    ) -> Result<(), DbError>;

    /// A step's explicit input workspaces, or `None` when it inherits all its
    /// `needs` (the implicit default).
    async fn step_inputs(&self, run: &RunId, step: &StepId)
        -> Result<Option<Vec<StepId>>, DbError>;

    /// Persist a step's published artifacts (ADR-0052, keyed per attempt by
    /// ADR-0056): immutable per `(name, step, attempt)` — a re-drive of the
    /// SAME attempt overwrites deterministically (same fence, same bytes),
    /// but a new attempt writes a NEW version and never destroys a prior
    /// attempt's evidence. `succeeded` records the attempt's verdict so the
    /// of-record resolution can prefer successful versions.
    async fn put_artifacts(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        succeeded: bool,
        artifacts: &[crate::ArtifactMeta],
        at: Timestamp,
    ) -> Result<(), DbError>;

    /// Every persisted artifact version of a run with its provenance,
    /// name-then-attempt ordered. The name-addressed of-record resolution
    /// (latest successful version per name) is the caller's projection.
    async fn artifacts_of_run(&self, run: &RunId) -> Result<Vec<crate::ArtifactRecord>, DbError>;
}

/// Gates (ADR-0008, ADR-0076 §7): which steps are gates and who may release
/// them, and each gate wait's open, inputs, note and resolution.
#[async_trait]
pub trait GateStore: Send + Sync {
    /// Mark a step as a gate of `kind` (`manual`/`timer`/`external`) — a durable
    /// suspend point that launches no Pod (ADR-0008). For a `timer` gate,
    /// `timer_seconds` is the wait after which the run auto-releases; `None` for
    /// other kinds.
    async fn set_step_gate(
        &self,
        run: &RunId,
        step: &StepId,
        kind: &str,
        timer_seconds: Option<i64>,
    ) -> Result<(), DbError>;

    /// The wait (seconds) of a `timer` gate, or `None` if the step is not a timer
    /// gate (or is unknown). Read at admission to decide auto-release.
    async fn gate_timer_seconds(&self, run: &RunId, step: &StepId) -> Result<Option<i64>, DbError>;

    /// Name the Principal that may release gate `step` (ADR-0076 §7): for a
    /// `plugin` gate, `plugin:<installation>`, with the connection it chose in
    /// each slot (ADR 0097 §3), `{slot: name}`; `None` when Run creation
    /// decided none. Written at Run creation, once.
    async fn set_gate_releaser(
        &self,
        run: &RunId,
        step: &StepId,
        releaser: &str,
        connections: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<(), DbError>;

    /// The Principal that may release gate `step`, if one is named.
    async fn gate_releaser(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError>;

    /// The connection plugin gate `step` chose in each slot, as Run creation
    /// stored it; `None` for a gate created before choices were stored, one
    /// whose choice was not decided, or another step. A slot it does not hold
    /// reads as `default` (`scarab_plugin::chosen_connections`). A stored
    /// value that is not a map of names is an error, never `default`.
    async fn gate_connections(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<std::collections::BTreeMap<String, String>>, DbError>;

    /// Store `inputs` on gate `step`'s wait `attempt` (ADR-0076 §7: a plugin
    /// gate's inputs, rendered when it is reached). Only while `attempt` is
    /// still `Running` and holds none: a wait's inputs are written once.
    /// Returns whether they were stored.
    ///
    /// Leader-only (git-bug aaf4e3e): fenced on `leader` in its own
    /// transaction.
    async fn set_gate_wait_inputs(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        inputs: &serde_json::Value,
    ) -> Result<bool, DbError>;

    /// The inputs stored on gate `step`'s wait `attempt`, if any.
    async fn gate_wait_inputs(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<serde_json::Value>, DbError>;

    /// Store `note` on gate `step`'s wait `attempt` while that wait is open
    /// (the Attempt `Running`), replacing any earlier note: why the releasing
    /// plugin has not answered yet, shown on the Run page. Not journalled;
    /// not leader-fenced (a plugin's API call writes it). Returns whether the
    /// wait was open.
    async fn set_gate_wait_note(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        note: &str,
        at: Timestamp,
    ) -> Result<bool, DbError>;

    /// The note last stored on gate `step`'s wait `attempt`, and when.
    async fn gate_wait_note(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<(String, Timestamp)>, DbError>;

    /// Append `event` while gate `step`'s wait `attempt` is open (the gate
    /// `Pending`, the Attempt `Running`), in one transaction that holds the
    /// wait until the event is stored: a fact about one wait (an approval,
    /// the approvals meeting the rules) never lands after the re-arm that
    /// closed it, where it would count for the next wait. Returns whether
    /// it was appended.
    async fn append_on_open_wait(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        event: &EventKind,
    ) -> Result<bool, DbError>;

    /// The open waits of `plugin` gates released by `releaser` in Runs of org
    /// `org` (ADR-0076 §7): the gate `Pending`, its last Attempt `Running`
    /// with its inputs stored. Ordered by [`PendingGateKey`], those after
    /// `after`, at most `limit`. The org is the Run's tenant org: a Run with
    /// none is in no org's list.
    ///
    /// [`PendingGateKey`]: crate::PendingGateKey
    async fn pending_plugin_gates(
        &self,
        org: &str,
        releaser: &str,
        after: Option<&crate::PendingGateKey>,
        limit: u32,
    ) -> Result<Vec<crate::PendingGateWait>, DbError>;

    /// The open waits of `manual` gates in tenanted Runs that are `Running`
    /// or `Suspended`, in the tenants `tenants` holds: the gate `Pending`,
    /// its last Attempt `Running`. Newest wait first ([`GateWaitCursor`]
    /// order), those after `after`, at most `limit`. Waits of other kinds
    /// and of other tenants are not read, so they never count toward
    /// `limit`.
    ///
    /// [`GateWaitCursor`]: crate::GateWaitCursor
    async fn open_gate_waits(
        &self,
        tenants: &crate::TenantScope,
        after: Option<&crate::GateWaitCursor>,
        limit: u32,
    ) -> Result<Vec<crate::GateWait>, DbError>;

    /// The distinct principals who approved gate `step` of `run` in its
    /// current wait, in approval order: [`gate_approvers`] over the Run's
    /// journal, reading only the events it looks at (the approvals and the
    /// re-arms) rather than the whole journal.
    ///
    /// [`gate_approvers`]: crate::gate_approvers
    async fn gate_wait_approvers(&self, run: &RunId, step: &StepId)
        -> Result<Vec<String>, DbError>;

    /// The gate waits of tenanted Runs, in the tenants `tenants` holds, that
    /// ended failed at or after `since` ([`GateFailure`]): rejections,
    /// plugin and external fails, expiries (marked `expired`), and the gates
    /// the scheduler failed for another reason. Newest first (by the
    /// verdict's `at`, then run id, step id, attempt id), at most `limit`.
    /// Verdicts of other tenants are not read, so they never count toward
    /// `limit`.
    ///
    /// [`GateFailure`]: crate::GateFailure
    async fn gate_failures_since(
        &self,
        tenants: &crate::TenantScope,
        since: Timestamp,
        limit: u32,
    ) -> Result<Vec<crate::GateFailure>, DbError>;

    /// Open gate `step`'s wait (slice b, criterion 3), atomically: `None`
    /// when the Run's intervention count is no longer `rearm_seq`, the count
    /// read with the steps that showed the gate reached
    /// ([`steps_with_rearm_seq`](StepStore::steps_with_rearm_seq)): a Rerun
    /// since then may have reopened a step the gate needs. Then, with the
    /// step row locked, `None` when the gate is no longer `Pending`; the open
    /// Attempt as-is when its last Attempt is still `Running` (no write);
    /// otherwise mint `a{n+1}` `Running` with `started_at` (clamped to no
    /// later than `at`) and append its `AttemptStarted` at `at` — in one
    /// transaction. The step-row lock is what serialises a mint against a
    /// concurrent [`resolve_gate_wait`](Self::resolve_gate_wait) or cancel: a
    /// mint can never land on a gate that already resolved. The Run's row is
    /// taken before the step's, as
    /// [`commit_intervention`](RunStore::commit_intervention) takes them.
    ///
    /// Leader-only (git-bug aaf4e3e): fenced on `leader` in its own
    /// transaction.
    async fn open_gate_wait(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        started_at: Timestamp,
        at: Timestamp,
    ) -> Result<Option<Attempt>, DbError>;

    /// End gate `step`'s wait per `res`, in ONE transaction: lock the step
    /// row (`None` unless it is `Pending`); close the fenced Attempt
    /// (`res.fence = Some(a)`: only while `a` is still `Running`, else `None`
    /// and nothing is written) or, unfenced, whichever Attempt is `Running` —
    /// minting one already closed when none is; CAS the step to
    /// `Succeeded|Failed`; and append
    /// [`gate_resolution_events`](crate::gate_resolution_events). Returns the
    /// closed Attempt's id when this call resolved the gate. A crash leaves
    /// either all of it or none of it.
    async fn resolve_gate_wait(
        &self,
        run: &RunId,
        step: &StepId,
        res: &crate::GateResolution,
    ) -> Result<Option<AttemptId>, DbError>;

    /// Write how `manual` gate `step`'s `approve_when` decided its reach
    /// (ADR-0091 §2), in ONE transaction, before anything shows its wait:
    /// `None`, and nothing written, unless the Run's intervention count is
    /// still `rearm_seq` (a Rerun, Retry or cancel committed since the
    /// decision's reads wins), the step is `Pending`, and its last Attempt
    /// is not `Running` (an open wait: its reach was decided). Then
    ///
    /// - [`GateReach::Approved`]: as [`resolve_gate_wait`](Self::resolve_gate_wait)
    ///   with no fence, its Attempt minted already closed;
    /// - [`GateReach::Waits`]: as [`open_gate_wait`](Self::open_gate_wait),
    ///   with the decision journalled after the `AttemptStarted`.
    ///
    /// `policy_decision`, the `gate.resolve` decision the reach was decided
    /// with ([`ConditionCheck::decision`](crate::ConditionCheck::decision)),
    /// is recorded in the Policies' decision log in the same transaction,
    /// and only when the reach is written.
    ///
    /// Returns the Attempt: closed `Succeeded` for an approval, `Running`
    /// for a wait.
    ///
    /// Leader-only: fenced on `leader` in its own transaction.
    ///
    /// [`GateReach::Approved`]: crate::GateReach::Approved
    /// [`GateReach::Waits`]: crate::GateReach::Waits
    #[allow(clippy::too_many_arguments)] // the wait's open arguments plus the decision and its guard
    async fn decide_gate_reach(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        started_at: Timestamp,
        at: Timestamp,
        reach: &crate::GateReach,
        policy_decision: Option<&serde_json::Value>,
    ) -> Result<Option<Attempt>, DbError>;
}

/// The journal: each Run's append-only event log, and the transactional
/// outbox whose messages are dispatched exactly once.
#[async_trait]
pub trait JournalStore: Send + Sync {
    /// The run's append-only event log, in append order (the SSE tail source).
    async fn events(&self, run: &RunId) -> Result<Vec<EventKind>, DbError>;

    /// The first [`EventPayload::Raw`](crate::EventPayload::Raw) event of the
    /// run whose value holds a `trigger.event` object: the trigger context
    /// Run creation records, `{ "trigger": { "event": … }, "actor": … }`.
    /// `None` when the run recorded none. A launch reads it for every Step,
    /// so a store should read only up to that event, not the whole log; this
    /// default reads the whole log.
    async fn run_trigger_record(&self, run: &RunId) -> Result<Option<serde_json::Value>, DbError> {
        Ok(self
            .events(run)
            .await?
            .into_iter()
            .find_map(|e| match e.kind {
                crate::EventPayload::Raw(v) if v["trigger"]["event"].is_object() => Some(v),
                _ => None,
            }))
    }

    /// What the journals of `gates` (each a Run and a gate Step of it) say of
    /// who asked for their waits, for every Run in one read: the events
    /// [`tells_who_asked`](crate::EventPayload::tells_who_asked) is true of,
    /// in append order. A Run with none has no entry. This default reads each
    /// whole log.
    async fn asks_of_gates(
        &self,
        gates: &[(RunId, StepId)],
    ) -> Result<std::collections::HashMap<RunId, Vec<EventKind>>, DbError> {
        let steps: Vec<&StepId> = gates.iter().map(|(_, step)| step).collect();
        let mut out = std::collections::HashMap::new();
        for (run, _) in gates {
            if out.contains_key(run) {
                continue;
            }
            let mut events = self.events(run).await?;
            events.retain(|e| e.kind.tells_who_asked(&steps));
            if !events.is_empty() {
                out.insert(run.clone(), events);
            }
        }
        Ok(out)
    }

    /// Append one entry to the run's append-only event log.
    async fn append_event(&self, event: &EventKind) -> Result<(), DbError>;

    /// Enqueue a message on the transactional outbox. Enqueuing the same
    /// `idempotency_key` twice is a no-op (the effect is enqueued exactly once).
    async fn enqueue_outbox(&self, msg: &OutboxMessage) -> Result<(), DbError>;

    /// The newest [`REFUSAL_STATUS`](crate::REFUSAL_STATUS) message for the
    /// status name `context` on `commit`, posted or not: that of the
    /// repository's own code and that of a fork's, so at most two, in no order.
    /// Those of another Project of the org whose binding has the same repository
    /// id count too (a renamed repository), as in
    /// [`RunStore::status_claims`].
    /// One with no `fork` in its payload (written before 0.32) counts as own
    /// code.
    async fn newest_refusal_statuses(
        &self,
        commit: crate::ProjectCommit<'_>,
        context: &str,
    ) -> Result<Vec<OutboxMessage>, DbError>;

    /// Claim up to `limit` undispatched outbox messages for `owner`, hiding them
    /// from other drainers for `visibility_ms` (a claim lease). When `kind` is
    /// `Some`, only messages of that kind are claimed — so independent drainers
    /// (launch intents vs. forge-status posts) never steal each other's work.
    /// Uses `FOR UPDATE SKIP LOCKED` so concurrent drainers get disjoint sets —
    /// no message is handed to two drainers at once. If the owner crashes before
    /// [`mark_dispatched`](Self::mark_dispatched), the claim expires and the
    /// message is redelivered (at-least-once); the consumer's fence makes the
    /// duplicate a no-op (ADR-0021).
    async fn claim_outbox(
        &self,
        owner: &str,
        kind: Option<&str>,
        limit: u32,
        visibility_ms: i64,
    ) -> Result<Vec<OutboxMessage>, DbError>;

    /// Extend `owner`'s claim on outbox message `id` by `visibility_ms` from
    /// now, and say whether `owner` still holds it. `false` means another
    /// drainer claimed the message since (`owner`'s claim lapsed, git-bug
    /// 068cc0b), or it was dispatched or dead-lettered: `owner` must stop
    /// driving it. A drainer renews while it works on a message, so a claim
    /// lapses only when its holder stops renewing (it died, or was paused
    /// past the window) and the message is then redelivered as before.
    async fn renew_outbox_claim(
        &self,
        id: OutboxId,
        owner: &str,
        visibility_ms: i64,
    ) -> Result<bool, DbError>;

    /// Make `owner`'s own unexpired claims on the pending `kind` messages
    /// whose idempotency keys are in `keys` claimable now, and return how
    /// many it changed (GH 287). Another drainer's claim is never changed:
    /// it may be driving that message at this moment. The caller must not
    /// be driving any of these messages itself either
    /// ([`AttemptWakes`](crate::AttemptWakes) leaves those out).
    async fn expedite_outbox_claims(
        &self,
        owner: &str,
        kind: &str,
        keys: &[String],
    ) -> Result<u64, DbError>;

    /// Mark a claimed outbox message dispatched, so it is never redelivered.
    async fn mark_dispatched(&self, id: OutboxId) -> Result<(), DbError>;

    /// Whether the outbox message with `idempotency_key` exists and is
    /// still pending — neither dispatched nor dead-lettered. A teardown asks
    /// it of an Attempt's `launch:` intent before calling an Attempt with no
    /// recorded handle gone: while that intent is pending a launch may be
    /// creating its unit right now.
    async fn outbox_key_pending(&self, idempotency_key: &str) -> Result<bool, DbError>;

    /// Record one failed delivery of an outbox message (ADR-0047 poison
    /// handling) and return the total failures so far. Benign redeliveries of
    /// in-flight work never call this — only a processing *error* counts.
    async fn record_outbox_failure(&self, id: OutboxId) -> Result<u32, DbError>;

    /// How often `id` failed since its last good delivery: what
    /// [`record_outbox_failure`](Self::record_outbox_failure) returned last, or
    /// 0. Every launch asks it.
    async fn outbox_failures(&self, id: OutboxId) -> Result<u32, DbError>;

    /// Forget the failed deliveries of `id` after a delivery succeeded, so the
    /// poison bound counts consecutive failures and an attempt wake may free
    /// the message's claim again.
    async fn clear_outbox_failures(&self, id: OutboxId) -> Result<(), DbError>;

    /// Permanently stop redelivering a poison message (ADR-0047): it is never
    /// claimed again but retained for diagnosis.
    async fn dead_letter_outbox(&self, id: OutboxId) -> Result<(), DbError>;

    /// Undispatched, non-dead-lettered outbox messages (ADR-0053 gauge — the
    /// backlog a stalled driver shows up as).
    async fn outbox_depth(&self) -> Result<u64, DbError>;

    /// When the oldest pending message of one of `kinds` was written: of each
    /// kind the one with the lowest id. `None` when none is pending.
    async fn oldest_pending_outbox(&self, kinds: &[&str]) -> Result<Option<Timestamp>, DbError>;
}

/// Retention (ADR-0050): the sweeps' work lists and deletes for log
/// indexes, artifacts, webhook deliveries and workspace-CAS roots, and the
/// pins that hold a Run's Workspace Snapshots past their TTL.
#[async_trait]
pub trait RetentionStore: Send + Sync {
    /// The early deletions of files of `run`, the first one first. Who reads a file
    /// of a Run asks this first.
    async fn run_file_deletions(&self, run: &RunId)
        -> Result<Vec<crate::RunFileDeletion>, DbError>;

    /// Delete up to `limit` webhook deliveries that arrived before `before`
    /// and that no try holds (a live lease keeps a delivery), each with
    /// every outcome recorded for it, in one transaction (ADR-0083 §8).
    /// Returns how many deliveries were deleted.
    async fn prune_webhook_deliveries(&self, before: Timestamp, limit: u32)
        -> Result<u64, DbError>;

    /// Look at the `limit` oldest outbox messages after `after`, and delete
    /// those that were sent and whose Run ended `kept_ms` or longer before
    /// `now`, or before the store's own clock when that says less. What stays,
    /// whatever its age: an unsent message, a dead letter, a
    /// [`REFUSAL_STATUS`](crate::REFUSAL_STATUS), and one whose Run does not
    /// exist.
    ///
    /// A message whose row is gone is not sent a second time. A Rerun or a Retry
    /// gives the Run another generation, another intervention count and other
    /// Attempt numbers, so its messages have other idempotency keys. One key can
    /// come back: that of a Check lane's verdict, when a status message that
    /// waited 90 days is sent at last. The forge then gets the standing status
    /// once more.
    async fn prune_sent_outbox(
        &self,
        after: OutboxId,
        now: Timestamp,
        kept_ms: i64,
        limit: u32,
    ) -> Result<OutboxPrune, DbError>;

    /// Runs that still hold log chunks and are due: they ended their own period
    /// of `periods` or longer before `now`, or before the store's own clock when
    /// that says less. The retention sweeper's work list (ADR-0050). A Run that is
    /// not due takes no place in `limit`. A Run that has not ended (including one
    /// suspended on a gate for weeks) is NEVER returned, regardless of age.
    async fn prunable_log_runs(
        &self,
        now: Timestamp,
        periods: &RetentionPeriods,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError>;

    /// The status and last status-change time of each of `runs` that exists
    /// in this database, in no particular order. An id this database does not
    /// know is left out, so a caller can tell "not ours" from "ours". The step
    /// Pod sweep (git-bug 986542a) reads it to decide which leftover Pods to
    /// delete.
    async fn run_settlements(&self, runs: &[RunId]) -> Result<Vec<RunSettlement>, DbError>;

    /// Prune a run's log index in one transaction (ADR-0050): mark every
    /// stream and every log unit the run has now as pruned (`closed`), delete
    /// its units' ledgers (`log_units`, their generations and
    /// `log_legacy_units` rows), delete its index rows, and note the run for a
    /// second delete of its bodies later. A late append of such a unit is
    /// refused. An Attempt that starts after this, by a Rerun or a Retry, stores
    /// its log. The caller deletes the bodies it returns after it.
    ///
    /// `None`, and nothing is written, when the run is no longer due by
    /// `now` and `periods` as [`prunable_log_runs`](Self::prunable_log_runs)
    /// has it: a Rerun can reopen a run after it was listed. The run's row is
    /// locked first, so a Rerun waits for this or this sees the Rerun.
    async fn prune_log_run(
        &self,
        run: &RunId,
        now: Timestamp,
        periods: &RetentionPeriods,
    ) -> Result<Option<DueFiles>, DbError>;

    /// Runs whose log index was pruned before `before` and whose bodies are
    /// due their second delete (a writer refused after its PUT can leave a
    /// body behind the first one), which covers the streams of
    /// [`pruned_log_streams`](Self::pruned_log_streams).
    async fn log_runs_to_redelete(
        &self,
        before: Timestamp,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError>;

    /// The streams of `run` whose log was pruned, with one for each log unit
    /// that had none: a body stored under one of them, or under a sidecar
    /// stream of one, belongs to no log that can still be read.
    async fn pruned_log_streams(&self, run: &RunId) -> Result<Vec<crate::LogStreamId>, DbError>;

    /// Take over up to `limit` Runs that a server built before
    /// [`pruned_log_streams`](Self::pruned_log_streams) pruned before `before`: mark every log
    /// unit each has now as pruned, and queue it for the second delete of this
    /// version. Until then such a Run takes no new stream, as that server
    /// deletes all its bodies by prefix.
    async fn adopt_old_log_prunes(&self, before: Timestamp, limit: u32) -> Result<(), DbError>;

    /// The second delete of `run`'s bodies is done.
    async fn forget_log_run_redelete(&self, run: &RunId) -> Result<(), DbError>;

    /// Runs that still hold artifacts and are due, as for
    /// [`prunable_log_runs`](Self::prunable_log_runs) (ADR-0050/0052).
    async fn prunable_artifact_runs(
        &self,
        now: Timestamp,
        periods: &RetentionPeriods,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError>;

    /// The artifacts of `run`, `None` when it is no longer due, checked and
    /// locked as in [`prune_log_run`](Self::prune_log_run). Deletes nothing.
    async fn artifacts_due(
        &self,
        run: &RunId,
        now: Timestamp,
        periods: &RetentionPeriods,
    ) -> Result<Option<DueFiles>, DbError>;

    /// Drop the metadata of `run`'s artifacts at `object_keys`, once the store
    /// has deleted those. An artifact that a later Attempt published stays.
    async fn delete_artifacts_of_run(
        &self,
        run: &RunId,
        object_keys: &[String],
    ) -> Result<(), DbError>;

    /// The workspace-CAS **mark set** roots (ADR-0050): the output snapshots
    /// of every step of every non-terminal run, plus terminal runs that
    /// settled at/after `terminal_cutoff`. A gate-suspended run is
    /// non-terminal, so its roots are ALWAYS marked, regardless of age.
    /// Covers EVERY attempt's snapshot, not just each step's latest
    /// (ADR-0056): an old Take's workspace view must never race the GC.
    ///
    /// A **pinned** run (ADR-0061 s5 — [`pin_run_snapshots`](Self::pin_run_snapshots))
    /// is in the mark set unconditionally, exactly like a non-terminal one. The
    /// pin belongs *here*, in the mark, and never as a filter over the delete
    /// list: a pinned root's whole transitive tree — every shared subtree and
    /// blob under it — must survive, and only marking achieves that.
    ///
    /// Each root travels with the time its reference was **recorded** (the
    /// EARLIEST recording when several rows share a root). The sweeper's
    /// torn-cold detection compares this against its grace window: a root
    /// recorded moments ago may have an ADR-0064 cold flush still in flight,
    /// so its missing-from-cold objects are counted but not alarmed, while one
    /// old recording proves the flush had time to land.
    async fn gc_workspace_roots(
        &self,
        terminal_cutoff: Timestamp,
    ) -> Result<Vec<(String, Timestamp)>, DbError>;

    /// **Pin** a Run's Workspace Snapshots (ADR-0061 s5): hold them out of the
    /// cold-tier sweep past their TTL, for an investigation. Durable and
    /// auditable — `by` and `at` are recorded, so "who kept this and when" is
    /// answerable later, and `event` joins the Run's log in the same
    /// transaction. Idempotent: re-pinning an already-pinned Run re-stamps
    /// it. Returns `false`, with nothing written, when there is no such Run.
    ///
    /// The pin acts on the **cold** tier's *time* bound only. It cannot promise
    /// anything about the warm workspace service, which is bounded by space and
    /// evicts LRU by design.
    async fn pin_run_snapshots(
        &self,
        run: &RunId,
        by: Option<&str>,
        at: Timestamp,
        event: &EventKind,
    ) -> Result<bool, DbError>;

    /// Release a [pin](Self::pin_run_snapshots), returning the Run's snapshots to
    /// the ordinary TTL, with `event` in the Run's log in the same
    /// transaction. A Run that is not pinned gets no event; `false` when
    /// there is no such Run.
    async fn unpin_run_snapshots(&self, run: &RunId, event: &EventKind) -> Result<bool, DbError>;

    /// One Run's cold-tier retention facts (ADR-0061 s5) — the TTL clock plus
    /// any pin. `None` when there is no such Run.
    async fn run_snapshot_retention(
        &self,
        run: &RunId,
    ) -> Result<Option<SnapshotRetention>, DbError>;

    /// Forget a workspace-CAS root that GC proved ABSENT from the object store
    /// (ADR-0050): clear every recorded output snapshot equal to `root`,
    /// returning how many references were cleared. A dangling root cannot be
    /// materialized ever again, so keeping the reference only makes every later
    /// pass re-walk and re-warn over the same dead hash.
    ///
    /// The caller MUST have observed a definitive NOT-FOUND for the root itself
    /// — never a merely transient read error (the tree may exist), and never an
    /// inner subtree (its parent still lists it, so its loss is real corruption
    /// to surface rather than a stale reference to drop).
    async fn forget_workspace_root(&self, root: &str) -> Result<u32, DbError>;
}

/// The keyed cache (ADR-0065 s1): the `(project, key, dir) → tree_root`
/// rows a save records and a launch restores from, and the cache scope each
/// Run reads and writes under.
#[async_trait]
pub trait CacheStore: Send + Sync {
    /// Record one keyed-cache save (ADR-0065 s1): upsert the `(project, key,
    /// dir) → tree_root` mapping, refreshing `saved_at` and the provenance on
    /// conflict. **Advisory only**: under replica-local warm + eviction a row
    /// means "a drain recently saved this tree warm somewhere" — a hint, never
    /// a promise. Callers treat failures as best-effort (log, never fail the
    /// step).
    #[allow(clippy::too_many_arguments)]
    async fn cache_record(
        &self,
        project: &str,
        key: &str,
        dir: &str,
        tree_root: &str,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        now: Timestamp,
    ) -> Result<(), DbError>;

    /// The `(dir, tree_root)` rows recorded for `(project, key)`, if any —
    /// the launch-time restore hints. Scoped by project: two tenants can
    /// never resolve each other's rows (the key itself is also project-salted,
    /// belt and braces).
    async fn cache_lookup(
        &self,
        project: &str,
        key: &str,
    ) -> Result<Vec<(String, String)>, DbError>;

    /// Stamp the Run's [`crate::CacheScope`], once at creation, beside the
    /// origin facts it is derived from. Fixed for the life of the Run, so a
    /// rerun or retry keys its Cache as the first launch did.
    async fn set_run_cache_scope(
        &self,
        run: &RunId,
        scope: &crate::CacheScope,
    ) -> Result<(), DbError>;

    /// The Run's cache scope, or `None` when it has none (no ref and no
    /// Environment, a Run created before scopes were stored, or an unknown
    /// Run). A Run with no scope has its Cache off.
    async fn run_cache_scope(&self, run: &RunId) -> Result<Option<crate::CacheScope>, DbError>;
}

/// The only source of "now" in the domain. Behind this port a real clock uses
/// the wall clock; the fake clock advances virtual time manually (DST).
#[async_trait]
pub trait Clock: Send + Sync {
    async fn now(&self) -> Timestamp;

    /// Wait `ms` milliseconds of real time. The scheduler paces its
    /// outbox-claim renewal with it while a message is being worked on
    /// (git-bug 068cc0b): the claim's expiry is the database's wall clock, so
    /// the pace is real time even under a fake `now`. It also bounds how long
    /// one launch may be worked on.
    async fn sleep(&self, ms: u64);
}
