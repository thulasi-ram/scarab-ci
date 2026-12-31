//! The Executor port: launching and observing units of execution, and reading
//! their logs; the cloud identities a launch hands it; and the values a launch
//! spec mounts into its unit, which the ledger records before the unit can
//! read them.

use std::collections::HashSet;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::withheld::{
    GivenCloudIdentity, GivenForgeToken, GivenRegistryCredential, StepCredentials,
};
use crate::{
    ExecError, MountedIdentity, MountedRepo, MountedValue, MountedValueKind, RunId, StepRun,
    StepSpec, Timestamp,
};

/// Opaque handle to a launched unit of execution (a pod, a local process…).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecHandle(pub String);

/// What one refresh of a unit's cloud identity tokens did
/// ([`Executor::refresh_identity_tokens`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityRefresh {
    /// The new tokens are written; the first of them to expire does so at
    /// `expires_at`, unix seconds.
    Replaced { expires_at: i64 },
    /// No credential was written, and none will be at a later refresh of
    /// this Attempt: the unit holds no cloud identity credential, or each
    /// identity it holds one for is withheld now (the Step's withheld list
    /// says why), and the backend emptied their keys.
    Stopped,
    /// The unit's identity Secret is gone, with its Pod: nothing was written.
    Gone,
    /// Nothing was written: `error` says why, for the server's log, and a
    /// later refresh tries again. `reason` is what everyone who can view the
    /// Run may read of it, when there is something. The tokens the unit
    /// holds expire at `expires_at` (unix seconds), when it is known.
    Failed {
        error: String,
        reason: Option<String>,
        expires_at: Option<i64>,
    },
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
    /// What the credential says of the Environment that governs the Run: its
    /// id, `before-approval-` and its id for an identity usable before
    /// approval, or `None` in a Run with no Environment, for which a
    /// credential says `none`.
    pub environment: Option<String>,
    /// The identity is usable before approval (ADR 0107).
    pub usable_before_approval: bool,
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

/// Why a launched execution failed, as classified by the **executor adapter**
/// (ADR-0047). A step is an opaque black box (ADR-0002), so only the adapter —
/// which alone observes the execution conditions around the box — can classify;
/// the pure engine consumes the class and never inspects backend state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureClass {
    /// The platform failed the step, not the step's own code (image pull,
    /// unschedulable, eviction, OOM-kill, node loss). `never_started: true`
    /// means the main process never ran ⇒ **no side effect is possible** ⇒
    /// safe to auto-retry without any author assertion (ADR-0047).
    Infra { never_started: bool },
    /// The step's own code produced a failing verdict (non-zero exit).
    Step,
    /// The step exceeded its deadline (kubelet `DeadlineExceeded`, local
    /// kill-timer). Post-start by definition.
    Timeout,
    /// The platform rejected the step's **configuration** before the main
    /// process could run — an invalid securityContext (e.g. a root-defaulting
    /// image under the non-root baseline, ADR-0039), a malformed image
    /// reference, a missing mounted secret/config key. Like `Infra {
    /// never_started: true }` the process never ran (no side effect is
    /// possible), but unlike it this is **permanent and author-fixable**:
    /// re-running the identical spec can never succeed. So it fails fast with a
    /// developer verdict (`Failed`) instead of churning the infra auto-retry
    /// budget and dead-lettering as an operator problem it is not.
    Config,
    /// The step's input **Workspace Snapshot no longer exists anywhere** —
    /// a live Depot answered 404, meaning its warm tier, its pack index AND
    /// the cold archive all miss it (evicted past retention, or the store was
    /// wiped). Ticket e140121. Like `Config` the process never ran and
    /// re-launching the identical spec can never succeed — but unlike it the
    /// author configured nothing wrong and the operator broke nothing: the
    /// CONTENT is gone, and the recovery is a Rerun/Retry, whose planner
    /// already widens to the producing steps via the `WorkspaceSnapshots`
    /// oracle (ADR-0061 s5). One attempt, run `Failed` (never
    /// `DeadLettered`), cause names that recovery.
    MissingInputs,
    /// The step's inputs could not be fetched because the **Data Depot**
    /// (the workspace service) was unreachable or failing for the whole of
    /// the fetcher's retry window (GH 298). Like never-started `Infra` the
    /// process never ran, so no side effect is possible; unlike it the cause
    /// is one service that is expected back (a Pod rescheduling, a volume
    /// re-attaching). So the engine does not spend the step's attempts on
    /// it: the step is launched again after a growing backoff, for a bounded
    /// time, and is recorded as `Infra { never_started: true }`.
    DepotUnavailable,
}

/// Observed state of a launched execution when polled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecState {
    /// The step's process has not started (scheduling, image pull, workspace
    /// fetch). An executor reports this only when it has no evidence the
    /// process ever started: the engine fails an attempt still Pending at
    /// its provisioning deadline as never started, and retries it
    /// automatically (git-bug cfb5edb).
    Pending,
    /// The step's process has started, or did start and its verdict is not
    /// readable yet.
    Running,
    /// The step's process exited, and its verdict waits on the backend (on
    /// k8s: the workspace and results sidecars stopping after their drain,
    /// or the Step's turn to be saved). The engine treats it as [`Running`],
    /// except that the step's `timeout:` no longer applies (GH 287). An
    /// executor that reports it bounds how long it does. One that cannot
    /// tell the two apart reports `Running`.
    ///
    /// [`Running`]: ExecState::Running
    Settling {
        /// The verdict is likely seconds away: poll again soon, not after a
        /// full outbox claim window.
        soon: bool,
    },
    Succeeded,
    /// Terminal failure, classified by the adapter (ADR-0047). `exit_code` is
    /// the step container's exit code when one exists (`Step` failures); infra
    /// failures that never produced a verdict carry `None`. `cause` is the
    /// adapter's human-readable diagnosis when it has one (ticket 4cf03d7 —
    /// e.g. "cold tier refused: …" from a lost-evidence drain, or an
    /// `outputs:` contract violation): the class says what POLICY applies,
    /// the cause says what actually happened. `None` when the class alone is
    /// the whole story.
    Failed {
        exit_code: Option<i32>,
        class: FailureClass,
        #[serde(default)]
        cause: Option<String>,
    },
    /// The backend lost the execution (vanished Pod, node stopped reporting).
    /// Conservatively treated as post-start — it cannot be proven the process
    /// never ran (ADR-0047).
    Lost,
}

/// A best-effort **live tail** of a running unit's combined stdout/stderr, pulled
/// by the control plane (ADR-0013). Chunk boundaries are arbitrary — whatever the
/// backend hands over — so the consumer (the log pipeline) treats the
/// concatenation of chunks as the byte stream. [`next_chunk`](LogChunks::next_chunk)
/// returns `Ok(None)` at end of stream: the unit finished and the backend closed
/// the log. Errors are non-fatal to the run (logs are best-effort, unlike the
/// acked results channel — ADR-0042); the caller logs and drops the tail.
#[async_trait]
pub trait LogChunks: Send {
    /// The next chunk of log bytes, or `Ok(None)` when the stream is exhausted.
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ExecError>;
}

/// Where a log read starts: [`Executor::log_stream`] and its sidecar and
/// service forms. A read always starts at the container log's first byte:
/// the log store compares it with what it stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFrom {
    /// The container log's first byte.
    Start,
}

/// The log source a [`Executor::log_source_state`] question is about.
#[derive(Debug, Clone)]
pub enum LogSourceRef {
    /// A step's main container.
    Step(StepRun),
    /// A sidecar container (`service-<i>`) of a step's unit.
    Sidecar { step: StepRun, container: String },
    /// A shared service instance's container, by launch handle.
    Service(ExecHandle),
}

/// What the backend says about a log source's container now. A log read
/// that ended cleanly asks it, to tell the container's end from a dropped
/// connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogSourceState {
    /// The container runs. `container_id` names this run of it.
    Running { container_id: Option<String> },
    /// The container ended and will start again (a restartable sidecar or
    /// shared service).
    Restarting,
    /// The container ended for good, at `finished_at` (backend clock).
    Ended {
        finished_at: Timestamp,
        container_id: Option<String>,
    },
    /// The unit is gone.
    Gone,
}

impl ExecState {
    /// Whether a unit in this state ran its process.
    pub fn process_ran(&self) -> bool {
        matches!(
            self,
            ExecState::Running
                | ExecState::Settling { .. }
                | ExecState::Succeeded
                | ExecState::Failed {
                    exit_code: Some(_),
                    ..
                }
        )
    }
}

/// Launches and observes units of execution on some backend (k8s, local…).
///
/// `launch` must be **idempotent on the step's fence**: called twice for the
/// same `{run, step, attempt}` (e.g. after a control-plane crash) it re-attaches
/// to the existing unit rather than starting a second one. The orchestrator owns
/// retries; the executor just reflects backend state (ADR-0004, 0020).
#[async_trait]
pub trait Executor: Send + Sync {
    /// Launch (or re-attach to) the unit for `step`, running `spec`.
    async fn launch(&self, step: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError>;
    async fn poll(&self, handle: &ExecHandle) -> Result<ExecState, ExecError>;

    /// Whether the unit's process has started, now or earlier; `false` for a
    /// unit that is gone. Only a read, asked before a [`cancel`](Self::cancel).
    /// The default polls: a backend whose [`poll`](Self::poll) also does work
    /// for an ended unit (k8s saves its workspace) must answer it itself.
    async fn has_started(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        Ok(self.poll(handle).await?.process_ran())
    }

    async fn cancel(&self, handle: &ExecHandle) -> Result<(), ExecError>;

    /// The handle [`launch`](Self::launch) creates (or adopts) for `step`'s
    /// fenced attempt, derived WITHOUT launching — `None` when this backend's
    /// units are not addressable before `launch` returns.
    ///
    /// A launch can create its unit and still return `Err` (k8s: the Pod
    /// create was accepted, then the per-Pod Secret upsert failed, or the
    /// create response was lost), and a control plane can die between a
    /// successful launch and recording the handle. Either way no handle is
    /// durable, and if the attempt then stops being wanted the redelivered
    /// launch is refused — so the engine tears down THIS handle instead,
    /// or the unit is orphaned and runs on unseen (git-bug 333d389). Cancelling a unit that was never created is a
    /// no-op, so answering `Some` costs one idempotent cancel.
    ///
    /// Required, never defaulted, for the same reason as
    /// [`torn_down`](Self::torn_down): a decorator falling back to a `None`
    /// default would silently reopen the orphan. Decorators forward it.
    fn unit_handle(&self, step: &StepRun) -> Option<ExecHandle>;

    /// Whether the unit behind `handle` is **gone** after a
    /// [`cancel`](Self::cancel) — not merely told to stop. A teardown intent
    /// is retired only once this is `true` (git-bug f22056d): until then the
    /// cancelled or superseded Step's unit may still be acting (on Kubernetes
    /// a deleted Pod runs on through its termination grace). A missing unit
    /// is `true`.
    ///
    /// Required, never defaulted: a default answer would be `true` for every
    /// backend that did not think about it, and a decorator falling back to
    /// it would retire teardowns early and silently reopen the overlap (the
    /// defaulted-method-on-decorators evidence drop). Decorators forward it;
    /// a backend whose `cancel` leaves nothing running answers `true`.
    async fn torn_down(&self, handle: &ExecHandle) -> Result<bool, ExecError>;

    /// The content-addressed output workspace snapshot the (successfully
    /// finished) unit produced — the CAS merkle-root hash the orchestrator
    /// records so a dependent can materialize it (ADR-0029). `None` when the unit
    /// produced no workspace (a side-effecting step) or the backend does not
    /// compute one. Default `None` so a backend that doesn't snapshot need not
    /// implement it.
    ///
    /// This is **where the bytes are** — an address. What restart invalidation
    /// compares is [`output_identity`](Executor::output_identity).
    async fn output(&self, _handle: &ExecHandle) -> Result<Option<String>, ExecError> {
        Ok(None)
    }

    /// The **content identity** of that same snapshot (ADR-0061 s8): the merkle
    /// fold with mtimes dropped — **what the bytes are**, not where they live.
    ///
    /// This, not [`output`](Executor::output), is what skip-if-unchanged compares
    /// (ADR-0027), and the two are different digests for a reason found on a live
    /// cluster (git-bug `945b1f4`): a tree hash covers each file's mtime, so a
    /// producer re-running writes identical bytes at a new wall clock and can
    /// never reproduce its own root. Comparing roots therefore always says
    /// "changed" and nothing downstream is ever skipped.
    ///
    /// `None` means the backend cannot tell, and the orchestrator then falls back
    /// to the root — which is the pre-identity behaviour: cascade, never a false
    /// skip.
    async fn output_identity(&self, _handle: &ExecHandle) -> Result<Option<String>, ExecError> {
        Ok(None)
    }

    /// The **named results** the (successfully finished) unit emitted via the
    /// results channel (ADR-0008: its `/scarab/results/*.json`), read back
    /// **before teardown** and returned as a typed `name → value` map (ADR-0041).
    /// The orchestrator persists them so a dependent can read them through
    /// `${{ outputs.<step>.<name> }}`. Default empty so a backend that captures
    /// none need not implement it.
    async fn results(
        &self,
        _handle: &ExecHandle,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, ExecError> {
        Ok(std::collections::BTreeMap::new())
    }

    /// The files under the results dir that [`results`](Self::results) did
    /// not read (git-bug 869e9e3, RS1): not named `<name>.json`, or not
    /// valid JSON. The orchestrator says them on the Step. Default none: a
    /// backend that reads no results, or whose list reaches the server
    /// another way (the k8s results sidecar sends it to the ingest).
    /// A **decorator** MUST forward this: the default would hide the list of
    /// the executor it wraps.
    async fn results_skipped(
        &self,
        _handle: &ExecHandle,
    ) -> Result<crate::SkippedResults, ExecError> {
        Ok(crate::SkippedResults::default())
    }

    /// Whether this backend publishes the files a Step's `artifacts:` globs
    /// match (ADR-0052). When it does not (the local executor, or a k8s
    /// executor with no artifact store), a Step's page says its `artifacts:`
    /// were not collected, rather than that each glob matched no file.
    /// Default `true`. A **decorator** MUST forward this.
    fn collects_artifacts(&self) -> bool {
        true
    }

    /// Whether the execution `handle` names ran in a unit made for
    /// BuildKit's process sandbox, its Step told so (git-bug dfa1b5f): on
    /// k8s, a Pod carrying the sandbox's annotation, whatever the setting of
    /// the server that settles it (a Pod adopted across an upgrade, or made
    /// by a replica with another setting, says what it was made as). After
    /// such a Step succeeds without the build library's
    /// [`PROCESS_SANDBOX_RESULT`](scarab_pipeline::PROCESS_SANDBOX_RESULT),
    /// its page says the library did not confirm the sandbox. `Err` = it
    /// could not be read (the Pod is gone); nothing is said then. Default
    /// `Ok(false)`. A **decorator** MUST forward this.
    async fn made_for_process_sandbox(&self, _handle: &ExecHandle) -> Result<bool, ExecError> {
        Ok(false)
    }

    /// How the backend **failed to deliver** a finished execution's results,
    /// or `Ok(None)` when it did not fail (delivered, nothing to deliver, or a
    /// backend that hands results over in-process through
    /// [`results`](Self::results)). A short clause naming the failure, e.g.
    /// "the results sidecar `scarab-results-egress` exited 1 (Error)".
    ///
    /// Built for git-bug `0cb5895`, so a failure reason can say the results
    /// were lost in delivery instead of blaming the author's step. Its one
    /// reader, the DeploymentRequest-incomplete reason, went with ADR-0074.
    /// `Err` = it **could not be checked** (a backend error, or the
    /// execution's unit is already gone). Never answer `Ok(None)` for "I
    /// could not look" — that reads as "delivered", and blames the author.
    ///
    /// **Deliberately REQUIRED — no default**, for the reason spelled out on
    /// [`workspace_provisioning`](Self::workspace_provisioning): a defaulted
    /// evidence method answers the default through a decorator instead of the
    /// executor it wraps, and nothing fails. Every impl must visibly decide.
    async fn results_delivery_failure(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<String>, ExecError>;

    /// The **artifacts** a finished execution published to `/scarab/artifacts/`
    /// (ADR-0052): collected post-step by the backend, blobs already in the
    /// object store; the orchestrator persists the metadata. Default empty.
    ///
    /// The blobs are uploaded BEFORE this is read, so a backend must not report
    /// an incomplete harvest as an empty one: "not settled yet" and "published
    /// nothing" are the same value here, and the orchestrator indexes on a
    /// terminal verdict exactly once. A backend whose harvest lands after the
    /// unit's exit (the k8s egress sidecar) therefore withholds the *Succeeded*
    /// verdict from [`poll`](Self::poll) until the harvest is durably recorded.
    /// A **decorator** MUST forward this: the empty default silently unindexes
    /// every uploaded artifact of the executor it wraps (98ea804).
    async fn artifacts(&self, _handle: &ExecHandle) -> Result<Vec<crate::ArtifactMeta>, ExecError> {
        Ok(Vec::new())
    }

    /// The **cache saves** a finished execution reported (ADR-0065 s1): the
    /// launch-resolved cache key plus each declared-and-present cache dir's
    /// subtree root, as verified by the Depot against the fence's own write
    /// ledger. The scheduler upserts these into the `cache_entries` mapping
    /// best-effort on success. Default `None` — a backend with no cache
    /// support (the local executor: parity explicitly deferred) saves
    /// nothing, harmlessly.
    ///
    /// A **decorator** MUST forward this: the `None` default silently drops
    /// every save of the executor it wraps (the same evidence-drop shape as
    /// [`artifacts`](Self::artifacts), 98ea804).
    async fn cache_saves(
        &self,
        _handle: &ExecHandle,
    ) -> Result<Option<crate::CacheSaves>, ExecError> {
        Ok(None)
    }

    /// What the backend observed while **provisioning** the unit's input
    /// workspace (ticket 2e1a458): the fan-in collision summary the fetcher
    /// left behind — on k8s, the fetch init container's bounded
    /// `terminated.message`. `Ok(None)` = this backend has no fan-in sensor
    /// (the local executor), the Pod is already gone (best-effort by
    /// contract), or the message was absent/malformed (an old wsfetch image;
    /// the reader warns and moves on). The scheduler turns a `Some` with
    /// `collisions > 0` into an `EventPayload::WorkspaceInputCollisions` at
    /// settle.
    ///
    /// **Deliberately REQUIRED — no default.** Every other evidence method
    /// here defaults, and that convention has now silently dropped evidence
    /// through decorators twice (`artifacts`, 98ea804; `output_identity`,
    /// 56220d7: a defaulted trait method on a decorator answers the default,
    /// not the wrapped executor, and nothing fails). A required method makes
    /// the compiler enforce what the comment on `artifacts` merely requests:
    /// every impl — decorators above all — must decide, visibly, whether to
    /// forward.
    async fn workspace_provisioning(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<crate::ProvisioningReport>, ExecError>;

    /// Why gate `gate` may not pass now, or `Ok(None)`. The scheduler asks
    /// before it releases a gate on its own verdict (a timer that elapsed),
    /// and fails the gate with this reason instead; the API's release and
    /// approve routes make the same check themselves. The yank check of
    /// ADR-0076 §6 answers here, the same check a launch makes, because a
    /// gate launches nothing and so never reaches [`launch`](Self::launch).
    ///
    /// **Deliberately REQUIRED — no default**, for the reason spelled out on
    /// [`workspace_provisioning`](Self::workspace_provisioning): a decorator
    /// that inherited a `None` default would release a gate the executor it
    /// wraps refuses, and nothing would fail. Decorators forward it.
    async fn gate_refusal(&self, gate: &StepRun) -> Result<Option<String>, ExecError>;

    /// Why gate `gate` of kind `plugin` may not open a new wait, or
    /// `Ok(None)`. The scheduler asks once per wait, when it reaches the
    /// gate and before its inputs render: at the first reach, and again
    /// each time a Rerun or a Retry re-arms it. On a `Some` it fails the
    /// gate with this reason instead of opening a wait that no plugin can
    /// answer, such as one whose chosen connection is no longer bound
    /// (git-bug 5a5a191). An `Err` ends the Run's tick with nothing
    /// written, as an `Err` from `gate_refusal` does: the Run's other gates
    /// and Steps wait for the next pass too, which asks again, and a
    /// failure that lasts past the tick failure deadline dead-letters the
    /// Run (ADR-0059).
    ///
    /// **Deliberately REQUIRED — no default**, as for
    /// [`gate_refusal`](Self::gate_refusal). Decorators forward it.
    async fn plugin_wait_refusal(&self, gate: &StepRun) -> Result<Option<String>, ExecError>;

    /// Whether `manual` gate `gate` may be **approved by its condition**
    /// now (ADR-0091 §2): the `gate.resolve` Policies' decision, made with
    /// no actor and `condition` (the condition and the values it read) in
    /// the input, the checkpoint a person's approval passes. The scheduler
    /// asks it, after [`gate_refusal`](Self::gate_refusal), when the
    /// condition is true; a [`refusal`](ConditionCheck::refusal)
    /// leaves the gate waiting for a person, with this reason. The
    /// implementation must not record the decision itself: it returns it in
    /// [`decision`](ConditionCheck::decision), which is written with
    /// the reach or not at all. An `Err` holds the gate for the next pass,
    /// with nothing journalled.
    ///
    /// **Deliberately REQUIRED — no default**, as for `gate_refusal`: a
    /// decorator that inherited a `None` default would let a condition
    /// approve a gate the Policies of the executor it wraps refuse.
    async fn check_condition(
        &self,
        gate: &StepRun,
        condition: &crate::GateCondition,
    ) -> Result<ConditionCheck, ExecError>;

    /// The backend's current **infra condition** for a launched unit, or
    /// `Ok(None)` when it has nothing noteworthy to say — the unit is running,
    /// or is merely early in a normal start (ADR-0068).
    ///
    /// This is the channel that answers "why is there no log yet". A Pod stuck
    /// `Unschedulable` or in `ImagePullBackOff` produces no stdout to tail, so
    /// [`log_stream`](Self::log_stream) is structurally empty for exactly the
    /// failures an operator most needs to see. The observer polls this while a
    /// step is in flight and appends to the run's activity log on *change*.
    ///
    /// Called on a cadence, so an implementation must be cheap and must never
    /// mutate: it is a read of state the backend already keeps. It is also
    /// strictly best-effort — an error here is logged and dropped, and must
    /// never influence the verdict that [`poll`](Self::poll) reports.
    ///
    /// **Deliberately REQUIRED — no default**, for the reason spelled out on
    /// [`workspace_provisioning`](Self::workspace_provisioning): a defaulted
    /// evidence method silently answers the default through a decorator rather
    /// than the executor it wraps, and nothing fails (`artifacts`, 98ea804;
    /// `output_identity`, 56220d7). Every impl must visibly decide.
    async fn infra_condition(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<crate::InfraCondition>, ExecError>;

    /// Delete the per-unit Secrets `handle`'s unit was given (the forge
    /// credential, the step's own secrets, the registry auth, the cloud
    /// identity tokens), by name, without reading them. Called once the Attempt has
    /// ended; the forge tokens to revoke come from the unit's value ledger,
    /// never from the backend. Missing Secrets are not an error. A backend
    /// that stores none answers `Ok(())`.
    ///
    /// **Deliberately REQUIRED — no default**, for the reason spelled out on
    /// [`workspace_provisioning`](Self::workspace_provisioning): a decorator
    /// that inherited a no-op default would leave every credential of the
    /// executor it wraps stored for as long as its unit is kept.
    async fn delete_unit_secrets(&self, handle: &ExecHandle) -> Result<(), ExecError>;

    /// Renew the cloud identity tokens of `step`'s running unit (ADR-0090),
    /// fenced to the Attempt it is refreshed for. `spec` is the Step's
    /// stored spec. Each layer does at a refresh what it does at a launch:
    /// the launch decorator decides each identity the unit holds a token
    /// for again and signs a new token into
    /// [`StepSpec::admitted_identities`]; the ledger layer records the new
    /// tokens before anything writes them; the backend **replaces** the
    /// data of the unit's identity Secret with them, empties the key of each
    /// identity `spec` no longer admits, and never creates it,
    /// so a Pod that is gone does not get its Secret back
    /// ([`IdentityRefresh::Gone`]). A backend that stores no identity
    /// Secret answers [`IdentityRefresh::Gone`].
    ///
    /// **Deliberately REQUIRED — no default**, for the reason spelled out on
    /// [`workspace_provisioning`](Self::workspace_provisioning): a decorator
    /// that inherited a default would stop every refresh of the executor it
    /// wraps, and each token would expire mid-Step.
    async fn refresh_identity_tokens(
        &self,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<IdentityRefresh, ExecError>;

    /// The state of a log source's container now (see [`LogSourceState`]).
    /// A log tail asks it when a read ends cleanly, and when a read of an
    /// ended unit goes quiet.
    ///
    /// **Deliberately REQUIRED — no default**: a decorator that answered a
    /// default would tell every tail the container ended (or never did), and
    /// the log store would close or re-read streams on a wrong answer.
    /// Decorators forward it; a backend without a log source answers
    /// [`LogSourceState::Gone`].
    async fn log_source_state(&self, src: &LogSourceRef) -> Result<LogSourceState, ExecError>;

    /// Open a best-effort **live tail** of the unit's stdout/stderr for `step`,
    /// keyed by its fence (ADR-0013). The control plane drains the returned
    /// [`LogChunks`] into the log pipeline while the step runs. `Ok(None)` means
    /// this backend has no log source — the default, so a backend without one need
    /// not implement it (the local/dev backend inherits the parent's stdio and
    /// does not tail). Takes the fenced [`StepRun`] rather than an [`ExecHandle`]
    /// because the source is derived from the fence — the same derivation `launch`
    /// uses — so the caller needs no handle bookkeeping to start a tail.
    ///
    /// A unit that may not be read (see
    /// [`ExecError::NotLedgerComplete`](crate::ExecError::NotLedgerComplete))
    /// answers that error; the check is made on the same object whose log is
    /// then read.
    async fn log_stream(
        &self,
        _step: &StepRun,
        _from: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        Ok(None)
    }

    /// Open a best-effort **live tail** of one of `step`'s co-located sidecar
    /// containers (ADR-0058 evidence): the same k8s log machinery as
    /// [`log_stream`](Self::log_stream) and the same reliability class (a dropped
    /// tail never fails the run), but pinned to `container` — a step sidecar
    /// service (`service-{i}`) rather than the main step container — so a step's
    /// sidecar output is captured as its own stream, distinct from the step's.
    /// `Ok(None)` = this backend has no log source (the default), a clean no-op.
    async fn sidecar_log_stream(
        &self,
        _step: &StepRun,
        _container: &str,
        _from: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        Ok(None)
    }

    /// Provision (or re-attach to) the standalone **shared-service** unit for
    /// `{run, take, name}` (ADR-0058): a service Pod + an address the Run's
    /// opt-in Steps reach as `<name>:<port>` + a NetworkPolicy scoping
    /// reachability to opt-in Pods. Returns a handle the orchestrator records
    /// for readiness polling and teardown. Idempotent on `{run, take, name}`
    /// (like `launch`). What every Take of a `{run, name}` shares (the address
    /// Steps resolve `<name>` to) the launch takes over from an older Take,
    /// never from a newer one, and never from another Run. The default **rejects** — a backend
    /// without cross-Pod networking (the host-process local executor) cannot run
    /// a shared service, mirroring how it rejects `clone`/`build`.
    ///
    /// [`ExecError::Refused`] says no retry changes the answer (a policy
    /// denies the unit, or the operator's config gives it something a
    /// service may not have): the scheduler fails the service at once with
    /// the reason. Any other error is retried until the service's readiness
    /// deadline.
    ///
    /// `org` is the Run's, `None` for a Run of no repository: a backend may
    /// give the units of some orgs a network permission of their own, as a
    /// step's [`StepSpec::org`](crate::StepSpec::org) does.
    async fn launch_service(
        &self,
        _run: &RunId,
        _take: i64,
        _name: &str,
        _spec: &scarab_pipeline::ServiceSpec,
        _org: Option<&str>,
    ) -> Result<ExecHandle, ExecError> {
        Err(ExecError::Launch(
            "this executor does not support shared services (container images need the k8s backend)"
                .to_string(),
        ))
    }

    /// The handle the unit [`launch_service`](Self::launch_service) creates
    /// for `{run, take, name}` maps to, when the backend derives it from them
    /// (the k8s executor names the service Pod for them), so a teardown
    /// reaches a unit whose handle was never recorded: a crash between the
    /// launch and the handle write (git-bug 7f46a1a). `None` (the default)
    /// when it does not. A decorator must forward it.
    fn service_unit_handle(&self, _run: &RunId, _take: i64, _name: &str) -> Option<ExecHandle> {
        None
    }

    /// Whether the shared-service unit behind `handle` has passed its readiness
    /// probe (ADR-0058) — the scheduler's readiness-gate release signal. Default
    /// `false` (never ready) so a backend that cannot observe it holds opt-in
    /// steps rather than releasing them prematurely.
    async fn service_ready(&self, _handle: &ExecHandle) -> Result<bool, ExecError> {
        Ok(false)
    }

    /// Tear down the shared-service unit behind `handle` (ADR-0058), riding the
    /// Run/Take-terminal teardown. Idempotent; a missing unit is success. Default
    /// no-op for backends that never launched one.
    ///
    /// It never removes what a newer Take of the same `{run, name}` owns, the
    /// shared DNS name included: a teardown intent is retried until the unit
    /// is gone, so it can run after a Rerun launched the next Take, whose
    /// Steps resolve that name.
    ///
    /// `Ok(true)` when nothing of the unit this teardown may remove is left.
    /// `Ok(false)` when it stopped the service but kept the address Steps
    /// reach it at, because a Step unit of the Run that uses the service
    /// may still run and still holds that address: removed, the address
    /// could be given to another Run's service while that Step can still
    /// connect to it (git-bug 4f40f09). The caller calls again later.
    async fn teardown_service(&self, _handle: &ExecHandle) -> Result<bool, ExecError> {
        Ok(true)
    }

    /// Open a best-effort **live tail** of a shared-service unit's stdout/stderr
    /// (ADR-0058 evidence), addressed by the launch `handle`. Same reliability
    /// class as [`log_stream`](Self::log_stream): the control plane drains the
    /// returned [`LogChunks`] into the log pipeline while the service runs, and a
    /// dropped tail never fails the run. `Ok(None)` = this backend has no log
    /// source (the default / the host-process local backend), a clean no-op.
    async fn service_log_stream(
        &self,
        _handle: &ExecHandle,
        _from: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        Ok(None)
    }
}

impl crate::StepSpec {
    /// Every value this launch spec mounts where the unit's containers can
    /// read it: the forge token, each resolved secret (and, when it is
    /// JSON, the long strings in it: [`Self::secret_strings`]), the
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
        out.extend(self.secret_strings());
        out.extend(self.identity_credential_values());
        out
    }

    /// The strings of at least [`MIN_DOCUMENT_STRING_BYTES`] bytes inside
    /// each resolved secret that is JSON ([`document_strings`]): a Step that
    /// prints one key of it (`jq -r .password`) prints a value its log is
    /// redacted with. At most [`MAX_SECRET_STRING_BYTES`] in all; a string
    /// that does not fit is left out.
    fn secret_strings(&self) -> Vec<MountedValue> {
        let mut room = MAX_SECRET_STRING_BYTES;
        let mut out = Vec::new();
        for value in self
            .resolved_secrets
            .iter()
            .flat_map(|(_, value)| document_strings(value))
        {
            if value.len() > room {
                continue;
            }
            room -= value.len();
            out.push(MountedValue {
                kind: MountedValueKind::SecretString,
                value,
                repo: None,
                minted: None,
                identity: None,
            });
        }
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

    /// What this launch copy of a Step's spec, with each credential decided,
    /// gives the Attempt `step` launches: names, ids and flags, never a value.
    /// `None` when it gives none.
    pub fn credentials_given(&self, step: &StepRun) -> Option<StepCredentials> {
        let forge_token = self.forge_token.as_ref().and_then(|f| {
            let minted = f.credential.as_ref()?.minted;
            Some(GivenForgeToken {
                repository: format!("{}/{}", f.owner, f.name),
                access: match f.access {
                    scarab_pipeline::ForgeToken::Read => "read",
                    scarab_pipeline::ForgeToken::Write => "write",
                }
                .to_string(),
                minted,
            })
        });
        let registry_source = self.registry_auth.as_ref().and_then(|r| {
            if r.registry_auth_json.is_some() {
                Some("secret")
            } else if r.derived_auth.is_some() {
                Some("forge")
            } else {
                r.from_placement_profile.then_some("placement_profile")
            }
        });
        let given = StepCredentials {
            step: step.step.0.clone(),
            attempt: step.current_attempt()?.id.0.clone(),
            secrets: self
                .resolved_secrets
                .iter()
                .map(|(name, _)| name.clone())
                .collect(),
            cloud_identities: self
                .admitted_identities
                .iter()
                .map(|a| GivenCloudIdentity {
                    name: a.name.clone(),
                    id: a.id.clone(),
                    target: self.identity_targets.get(&a.name).cloned(),
                    usable_before_approval: a.usable_before_approval,
                })
                .collect(),
            forge_token,
            registry_credential: registry_source.map(|source| GivenRegistryCredential {
                source: source.to_string(),
            }),
        };
        let nothing = given.secrets.is_empty()
            && given.cloud_identities.is_empty()
            && given.forge_token.is_none()
            && given.registry_credential.is_none();
        (!nothing).then_some(given)
    }
}

/// The shortest string of a credential document, or of a secret that is
/// JSON, recorded on its own ([`StepSpec::identity_credential_values`],
/// [`StepSpec::mounted_secret_values`]): shorter ones (a version, a type, a
/// date, a user name) would redact ordinary log text.
pub const MIN_DOCUMENT_STRING_BYTES: usize = 16;

/// The most bytes of strings inside its JSON secrets a Step's log is
/// redacted with. They do not count toward the size of the secrets
/// themselves, so this bounds the memory they take.
const MAX_SECRET_STRING_BYTES: usize = 64 * 1024;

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
    let known: HashSet<&str> = decoded.iter().map(String::as_str).collect();
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut add = |form: Vec<u8>| {
        if seen.insert(form.clone()) {
            out.push(form);
        }
    };
    for s in &decoded {
        add(s.clone().into_bytes());
        let encoded = serde_json::to_string(s).unwrap_or_default();
        add(encoded.as_bytes()[1..encoded.len() - 1].to_vec());
    }
    for raw in raw_string_literals(document) {
        if serde_json::from_slice::<String>(&[b"\"", raw, b"\""].concat())
            .is_ok_and(|s| known.contains(s.as_str()))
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
/// in document order.
fn long_strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) if s.len() >= MIN_DOCUMENT_STRING_BYTES => {
            out.push(s.clone());
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| long_strings(v, out)),
        serde_json::Value::Object(map) => map.values().for_each(|v| long_strings(v, out)),
        _ => {}
    }
}

#[cfg(test)]
mod mounted_tests {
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

    /// Kills: `jq -r .db.next` of a JSON secret stored in the log; the
    /// strings of a large secret recorded without a limit.
    #[test]
    fn the_long_strings_of_a_json_secret_are_recorded_up_to_a_limit() {
        let strings = |secret: String| -> Vec<String> {
            let mut spec: crate::StepSpec =
                serde_json::from_value(serde_json::json!({"image": "i", "command": [], "env": []}))
                    .unwrap();
            spec.resolved_secrets =
                crate::ResolvedSecrets(vec![("DB".to_string(), secret.into_bytes())]);
            let mut all = spec.mounted_secret_values().into_iter();
            assert_eq!(all.next().unwrap().kind, MountedValueKind::Secret);
            all.map(|v| {
                assert_eq!(v.kind, MountedValueKind::SecretString);
                String::from_utf8(v.value).unwrap()
            })
            .collect()
        };
        assert_eq!(
            strings(r#"{"user":"billing_rw","db":{"next":"n3w-Pa55-example-c3d4"}}"#.into()),
            ["n3w-Pa55-example-c3d4"]
        );
        assert!(strings("n3w-Pa55-example-c3d4".into()).is_empty());
        let big = "x".repeat(MAX_SECRET_STRING_BYTES);
        assert_eq!(
            strings(format!(
                r#"["n3w-Pa55-example-c3d4","{big}","another-long-password"]"#
            )),
            ["n3w-Pa55-example-c3d4", "another-long-password"]
        );
    }
}

/// What [`Executor::check_condition`] says of an approval by condition
/// (ADR-0091 §2).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConditionCheck {
    /// Why the approval is refused; `None` lets the condition approve.
    pub refusal: Option<String>,
    /// The `gate.resolve` decision as the server's decision log records it,
    /// when Policies were consulted. Opaque to the engine:
    /// [`GateStore::decide_gate_reach`] writes it in the transaction that
    /// writes the reach, so it is recorded exactly when the reach is, and
    /// never for one that a crash, a lost lease or an intervention cut
    /// short (the next pass decides again and brings its own).
    ///
    /// [`GateStore::decide_gate_reach`]: crate::stores::GateStore::decide_gate_reach
    pub decision: Option<serde_json::Value>,
}
