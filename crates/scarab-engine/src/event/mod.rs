//! The append-only event log: an event, its payload, and the records the payload carries.

use serde::{Deserialize, Serialize};

use crate::{AttemptId, FailureKind, RunId, RunStatus, StepId, StepStatus, Timestamp};

mod guarded_off;
mod skip_condition;

pub use guarded_off::guarded_off_steps;
pub(crate) use skip_condition::skip_when_refusal;
pub use skip_condition::{
    gate_rejection, skip_when_reach, skipped_by_condition, skipped_by_condition_cascade,
    SkipWhenReach,
};

/// An entry in the append-only event log that is the run's source of truth.
///
/// The `version` field makes the log **version-tolerant**: older events with
/// a lower `version` can still be folded by newer code, and new fields are
/// added with defaults keyed off the version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventKind {
    /// Schema version of this event's payload.
    pub version: u32,
    pub run: RunId,
    pub kind: EventPayload,
    pub at: Timestamp,
}

/// How a write reached Scarab when a PrincipalToken made it rather than its
/// Principal's own session (ADR-0086 §6). Recorded beside `by` on the events
/// that name who acted, so the Run page can say "Rerun by alice through API
/// token ci-bot", or "via claude.ai, through plugin:mcp". Absent for a
/// browser or CLI session.
///
/// Read-compatible both ways: an event without it reads as `None`, and a
/// binary that predates a field of it ignores that field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationTrail {
    /// The PrincipalToken's row id. Never the secret.
    pub token_id: String,
    /// The PrincipalToken's name when it was used. Its row is deleted 30 days after
    /// it ended, and this record stays. Absent on events from before 0.34.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_name: Option<String>,
    /// The PrincipalToken's kind: `issued` or `oauth`. Text, so a binary that
    /// predates a kind still reads the event.
    pub token_kind: String,
    /// The OAuth client an `oauth` token was granted to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_client: Option<String>,
    /// The Plugin installation (its id) the write came through, when a
    /// Plugin made it with a DelegatedCallerHandle (ADR-0086 §4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_installation: Option<String>,
}

/// A gate's `approve_when` as it was decided (ADR-0091 §2): the condition
/// as written and the values it read, by the path it read them at
/// (`outputs.coverage.percent`). Journaled with the decision, so a replay
/// gives the same answer without deciding it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateCondition {
    pub expression: String,
    #[serde(default)]
    pub values: std::collections::BTreeMap<String, serde_json::Value>,
}

/// The `event` of the [`EventPayload::Raw`] entry a
/// [`GateConditionNotApproved`] is.
pub const GATE_CONDITION_NOT_APPROVED: &str = "GateConditionNotApproved";

/// A `manual` gate's `approve_when` did not approve it when it was reached
/// (ADR-0091 §2), so its wait opened for a person: journaled in the
/// transaction that opens the wait, right after its `AttemptStarted`, so the
/// decision is made once per reach. `reason` says why when it was not a
/// plain `false`: a value the condition read was missing or of the wrong
/// type, it did not evaluate, or a `gate.resolve` Policy refused the
/// approval.
///
/// An [`EventPayload::Raw`] entry, as a
/// [`StepRetryDeferred`](crate::StepRetryDeferred) is: the events table is
/// decoded strictly, so a server from before this record (0.18) could not
/// read any event of a Run that carried a new variant, during a rolling
/// update or after a rollback. It reads a Raw entry, and ignores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateConditionNotApproved {
    pub step: StepId,
    pub condition: GateCondition,
    pub reason: Option<String>,
}

impl GateConditionNotApproved {
    /// The event-log entry that records it.
    pub fn payload(&self) -> EventPayload {
        let mut v = serde_json::json!({
            "event": GATE_CONDITION_NOT_APPROVED,
            "step": self.step.0,
            "condition": {
                "expression": self.condition.expression,
                "values": self.condition.values,
            },
        });
        if let Some(reason) = &self.reason {
            v["reason"] = reason.clone().into();
        }
        EventPayload::Raw(v)
    }

    /// The record `payload` is, or `None` for any other entry.
    pub fn from_payload(payload: &EventPayload) -> Option<Self> {
        let EventPayload::Raw(v) = payload else {
            return None;
        };
        if v["event"] != GATE_CONDITION_NOT_APPROVED {
            return None;
        }
        Some(Self {
            step: StepId(v["step"].as_str()?.to_string()),
            condition: serde_json::from_value(v["condition"].clone()).ok()?,
            reason: v["reason"].as_str().map(str::to_string),
        })
    }
}

/// The `event` of the [`EventPayload::Raw`] entry a [`StepGuardedOff`] is.
pub const STEP_GUARDED_OFF: &str = "StepGuardedOff";

/// Run creation left `step` out of the Run by its own `when:` (or, for a
/// library Step, its guard): it is guarded off (ADR 0093) and stays Skipped
/// for the whole Run. Journaled in the same commit as the Step's
/// `Pending → Skipped` transition, so a Rerun or Retry reads the decision
/// instead of telling it apart from a skip for a need by position.
///
/// An [`EventPayload::Raw`] entry, as a [`GateConditionNotApproved`] is: the
/// events table is decoded strictly, so a server from before this record
/// could not read any event of a Run that carried a new variant, during a
/// rolling update or after a rollback. It reads a Raw entry, and ignores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepGuardedOff {
    pub step: StepId,
}

impl StepGuardedOff {
    /// The event-log entry that records it.
    pub fn payload(&self) -> EventPayload {
        EventPayload::Raw(serde_json::json!({
            "event": STEP_GUARDED_OFF,
            "step": self.step.0,
        }))
    }

    /// The record `payload` is, or `None` for any other entry.
    pub fn from_payload(payload: &EventPayload) -> Option<Self> {
        let EventPayload::Raw(v) = payload else {
            return None;
        };
        if v["event"] != STEP_GUARDED_OFF {
            return None;
        }
        Some(Self {
            step: StepId(v["step"].as_str()?.to_string()),
        })
    }
}

/// The `event` of the [`EventPayload::Raw`] entry a [`StepSkippedByCondition`] is.
pub const STEP_SKIPPED_BY_CONDITION: &str = "StepSkippedByCondition";

/// `step`'s `skip_when` was true when the Step was reached (ADR-0094 §1): it
/// is **Skipped by condition**. Journaled in the same commit as the Step's
/// `Pending → Skipped` transition, right before it, with the condition and
/// the values it read, so a replay reads the decision instead of deciding
/// again. It is never read as guarded off.
///
/// An [`EventPayload::Raw`] entry, as a [`GateConditionNotApproved`] is, so a
/// server from before it still reads the Run's log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepSkippedByCondition {
    pub step: StepId,
    pub condition: GateCondition,
}

impl StepSkippedByCondition {
    /// The event-log entry that records it.
    pub fn payload(&self) -> EventPayload {
        EventPayload::Raw(serde_json::json!({
            "event": STEP_SKIPPED_BY_CONDITION,
            "step": self.step.0,
            "condition": {
                "expression": self.condition.expression,
                "values": self.condition.values,
            },
        }))
    }

    /// The record `payload` is, or `None` for any other entry.
    pub fn from_payload(payload: &EventPayload) -> Option<Self> {
        let EventPayload::Raw(v) = payload else {
            return None;
        };
        if v["event"] != STEP_SKIPPED_BY_CONDITION {
            return None;
        }
        Some(Self {
            step: StepId(v["step"].as_str()?.to_string()),
            condition: serde_json::from_value(v["condition"].clone()).ok()?,
        })
    }
}

/// The `event` of the [`EventPayload::Raw`] entry a [`SkipWhenNotSkipped`] is.
pub const SKIP_WHEN_NOT_SKIPPED: &str = "SkipWhenNotSkipped";

/// `step`'s `skip_when` did not skip it when it was reached (ADR-0094 §4),
/// journaled once per reach so the decision is not made again. `reason`
/// says why: the condition is false, or (`error`) it has no value (a
/// Result the Step did not publish, a value that is not a boolean, an
/// error). A gate is then decided as it would be without the key; a
/// container Step runs, or, on an `error`, fails with failure class
/// `config` when it launches.
///
/// An [`EventPayload::Raw`] entry, as a [`GateConditionNotApproved`] is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkipWhenNotSkipped {
    pub step: StepId,
    pub condition: GateCondition,
    pub reason: String,
    /// The condition has no value, rather than being `false`.
    pub error: bool,
}

impl SkipWhenNotSkipped {
    /// The event-log entry that records it.
    pub fn payload(&self) -> EventPayload {
        EventPayload::Raw(serde_json::json!({
            "event": SKIP_WHEN_NOT_SKIPPED,
            "step": self.step.0,
            "condition": {
                "expression": self.condition.expression,
                "values": self.condition.values,
            },
            "reason": self.reason,
            "error": self.error,
        }))
    }

    /// The record `payload` is, or `None` for any other entry.
    pub fn from_payload(payload: &EventPayload) -> Option<Self> {
        let EventPayload::Raw(v) = payload else {
            return None;
        };
        if v["event"] != SKIP_WHEN_NOT_SKIPPED {
            return None;
        }
        Some(Self {
            step: StepId(v["step"].as_str()?.to_string()),
            condition: serde_json::from_value(v["condition"].clone()).ok()?,
            reason: v["reason"].as_str().unwrap_or_default().to_string(),
            error: v["error"].as_bool().unwrap_or(false),
        })
    }
}

/// The reason journalled on `StepSkipped` for a gate whose dependents have all
/// finished, so its verdict can no longer change the Run (git-bug 2c37802).
pub const GATE_NO_LONGER_NEEDED: &str = "no longer needed: every step that needs it has finished";

/// The `event` of the [`EventPayload::Raw`] entry a [`SkipWhenAskedAnyway`] is.
pub const SKIP_WHEN_ASKED_ANYWAY: &str = "SkipWhenAskedAnyway";

/// **Ask anyway** (ADR-0094 §7): `by` re-armed gate `step`, which was
/// Skipped by condition, without its `skip_when` for this reach. Journaled
/// in the Rerun's commit, after the gate's re-arm, so the reach it starts
/// waits for a person: neither its `skip_when` nor its `approve_when` is
/// decided.
///
/// An [`EventPayload::Raw`] entry, as a [`GateConditionNotApproved`] is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkipWhenAskedAnyway {
    pub step: StepId,
    pub by: Option<String>,
    pub via: Option<DelegationTrail>,
}

impl SkipWhenAskedAnyway {
    /// The event-log entry that records it.
    pub fn payload(&self) -> EventPayload {
        let mut v = serde_json::json!({
            "event": SKIP_WHEN_ASKED_ANYWAY,
            "step": self.step.0,
        });
        if let Some(by) = &self.by {
            v["by"] = by.clone().into();
        }
        if let Some(via) = &self.via {
            v["via"] = serde_json::to_value(via).unwrap_or_default();
        }
        EventPayload::Raw(v)
    }

    /// The record `payload` is, or `None` for any other entry.
    pub fn from_payload(payload: &EventPayload) -> Option<Self> {
        let EventPayload::Raw(v) = payload else {
            return None;
        };
        if v["event"] != SKIP_WHEN_ASKED_ANYWAY {
            return None;
        }
        Some(Self {
            step: StepId(v["step"].as_str()?.to_string()),
            by: v["by"].as_str().map(str::to_string),
            via: serde_json::from_value(v["via"].clone()).ok(),
        })
    }
}

/// The `event` of the [`EventPayload::Raw`] entry a [`GateAskedAgain`] is.
pub const GATE_ASKED_AGAIN: &str = "GateAskedAgain";

/// `manual` gate `step` was reached again in a Run in which a person,
/// `rejected_by`, rejected it (at `rejected_at`): the reach waits for a
/// person, and neither its `skip_when` nor its `approve_when` is decided.
/// A rejection is never overturned by a condition within the Run,
/// whatever re-arms the gate: a Retry, a Rerun of it or of a Step before
/// it, after an expiry or a cancel. A new Run decides afresh. The scheduler
/// journals it when the gate is reached, once per reach
/// ([`gate_rejection`](crate::gate_rejection) reads the rejection).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateAskedAgain {
    pub step: StepId,
    pub rejected_by: String,
    pub rejected_at: Timestamp,
}

impl GateAskedAgain {
    /// The event-log entry that records it.
    pub fn payload(&self) -> EventPayload {
        EventPayload::Raw(serde_json::json!({
            "event": GATE_ASKED_AGAIN,
            "step": self.step.0,
            "rejected_by": self.rejected_by,
            "rejected_at": self.rejected_at.0,
        }))
    }

    /// The record `payload` is, or `None` for any other entry.
    pub fn from_payload(payload: &EventPayload) -> Option<Self> {
        let EventPayload::Raw(v) = payload else {
            return None;
        };
        if v["event"] != GATE_ASKED_AGAIN {
            return None;
        }
        Some(Self {
            step: StepId(v["step"].as_str()?.to_string()),
            rejected_by: v["rejected_by"].as_str().unwrap_or_default().to_string(),
            rejected_at: Timestamp(v["rejected_at"].as_i64().unwrap_or_default()),
        })
    }
}

/// The discriminated payload carried by an [`EventKind`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventPayload {
    RunCreated,
    RunTransitioned {
        from: RunStatus,
        to: RunStatus,
    },
    StepTransitioned {
        step: StepId,
        from: StepStatus,
        to: StepStatus,
    },
    AttemptStarted {
        step: StepId,
        attempt: AttemptId,
    },
    AttemptFinished {
        step: StepId,
        attempt: AttemptId,
        failure: Option<FailureKind>,
        /// The executor's human-readable cause for the failure, when it
        /// reported one (ticket 4cf03d7). Explicitly `#[serde(default)]`:
        /// this event IS persisted in the events table and replayed, so a row
        /// appended before the field existed must still deserialize.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<String>,
        /// The process's exit code, when it exited non-zero and the backend
        /// reported it. Absent on events written before the field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// The step failed with an exit code its `allow_failure` names
        /// (ADR-0088), which does not fail the Run. A failure in a Check
        /// lane does not either and is not marked here: the lane is the
        /// step's, not the attempt's. A field, not a new variant or status, because an
        /// older replica decodes the log strictly and ignores a field it does
        /// not know.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allowed_failure: bool,
    },
    /// A single approval was recorded against a `manual` gate by the named
    /// principal (ADR-0037). Append-only, accumulating — the run stays suspended
    /// until enough distinct approvers satisfy the environment's rules, at which
    /// point [`GateReleased`](EventPayload::GateReleased) finalizes the gate.
    GateApproved {
        step: StepId,
        by: String,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    GateReleased {
        step: StepId,
    },
    /// The approvals of an **Environment approval gate**'s current wait met
    /// its Environment's rules (ADR-0078 §4). The server appends it when an
    /// approval completes them; it does not release the gate by itself.
    ///
    /// - `release_at` (Unix ms) — the earliest the gate releases: its wait
    ///   clock's start plus the Environment's wait timer. When that is
    ///   already past, the server releases the gate at once; otherwise the
    ///   scheduler does when it passes.
    /// - `approvers`, `required` — the Environment's approver set (sorted)
    ///   and required count at that moment. Every launch of a Step behind
    ///   the gate that uses the Environment's authority compares the set it
    ///   sees then against these, and is refused when they differ.
    ///
    /// **Forward-only**: a binary from before this variant cannot replay a
    /// log that carries it.
    EnvironmentApprovalMet {
        step: StepId,
        approvers: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required: Option<u32>,
        release_at: i64,
    },
    /// A step was skipped on restart because its inputs were unchanged — its
    /// prior output is carried forward rather than recomputed (ADR-0027). Surfaced
    /// explicitly so a "smart" skip is never mysterious.
    StepSkipped {
        step: StepId,
        reason: String,
    },
    /// The run was dead-lettered (ADR-0047): the system could not obtain a
    /// verdict (infra retries exhausted / a lost execution / poison). The
    /// **operator** signal — `reason` carries the diagnostics.
    RunDeadLettered {
        reason: String,
    },
    /// The run's creation failed after its row existed
    /// ([`RunCreationStore::begin_run_creation`]): a step the trigger cannot run, a rejected
    /// privilege request, a store error. `reason` is that error. The run goes
    /// `Pending → Failed` in the same commit and is never scheduled.
    ///
    /// **Forward-only**: a binary from before this variant cannot replay a
    /// log that carries it.
    ///
    /// [`RunCreationStore::begin_run_creation`]: crate::stores::RunCreationStore::begin_run_creation
    RunCreationFailed {
        reason: String,
    },
    /// An operator requested a run cancel via the API (ADR-0054). Emitted
    /// BEFORE the cancel transitions so an operator-initiated cancel is
    /// attributable and distinguishable from the system's concurrency
    /// auto-cancel (`CancelInProgress`, which emits no such event). `by` is the
    /// acting principal's subject (`None` only when auth is off), mirroring
    /// [`RunRerunRequested`](EventPayload::RunRerunRequested).
    RunCancelRequested {
        by: Option<String>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// An unapproved gate outlived its opt-in `gate.expires_after` deadline and
    /// failed the run (ADR-0047). Still emitted beside the
    /// [`GateResolved`](EventPayload::GateResolved) that now carries the
    /// verdict, so readers keyed on it keep working.
    GateExpired {
        step: StepId,
    },
    /// A gate's wait **resolved** — passed or failed — and this is the
    /// journalled verdict (slice b, criterion 3). Appended exactly once per
    /// gate Attempt, and only after the guarded step transition out of
    /// `Pending` succeeded (a racing resolver that lost the CAS appends
    /// nothing). A terminal gate is never re-evaluated: readers take the
    /// verdict from here, never by re-deriving it.
    ///
    /// - `attempt` — the gate Attempt (one per wait episode) this closes.
    /// - `passed` — `true`: the gate step went `Succeeded` (a release, an
    ///   elapsed timer); `false`: it went `Failed` with
    ///   [`FailureKind::Gate`].
    /// - `reason` — the human line: why it failed ("not released within
    ///   300s of its needs finishing"), or how it passed.
    /// - `deployment` — retired with the Deployment record (ADR-0074): a
    ///   DeploymentGate's verdict carried the Deployment it waited on. Kept
    ///   only so events already in the log decode; nothing writes it.
    /// - `by` — who decided, when a person or system did: the principal who
    ///   rejected the gate (`reject_gate`), or `external:{step}` for an
    ///   external gate failed by its token. `None` for a release, a timer and
    ///   an expiry; absent on the wire when `None`.
    /// - `condition` — set when the gate was **approved by condition**
    ///   (ADR-0091 §2): its `approve_when` and the values it read. The
    ///   condition, not a Principal, is the actor, so `by` is `None`.
    ///   Absent on events recorded before it existed.
    ///
    /// **Forward-only**: a binary from before this variant cannot replay a
    /// log that carries it.
    GateResolved {
        step: StepId,
        attempt: AttemptId,
        passed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deployment: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<GateCondition>,
    },
    /// A human requested a step rerun (ADR-0056) — the **Take boundary**.
    /// Emitted before any re-arming, so a Take view is a pure replay up to
    /// this event. `invalidated` is the resolved invalidation set (target +
    /// transitive descendants) recorded at press time — deterministic record,
    /// not re-derivation; `by` is the acting principal's subject (the
    /// who-reran-this audit fact, `None` only when auth is off).
    ///
    /// Serialized tag is `RunRerunRequested`; the `RunRestartRequested` alias
    /// keeps events persisted before the restart→rerun rename (2026-07-23)
    /// deserializable — zero-migration, since the DB read path is pure serde
    /// and nothing keys SQL on the tag string.
    #[serde(rename = "RunRerunRequested", alias = "RunRestartRequested")]
    RunRerunRequested {
        target: StepId,
        invalidated: Vec<StepId>,
        by: Option<String>,
        /// The members of `invalidated` that are **upstream** of the target and
        /// are there only because a Workspace Snapshot they produced is gone
        /// (ADR-0061 s5): the rerun was *widened* to regenerate expired inputs
        /// instead of failing a step that could never be provisioned. Empty on
        /// an ordinary rerun, and on every event recorded before widening
        /// existed — hence `default`, which is what keeps the read path
        /// zero-migration (ADR-0022 expand-contract).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        widened: Vec<StepId>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// A human retried a **Failed** step (ADR-0056 amendment 2026-07-22) — an
    /// attribution/audit fact, **NOT a Take boundary**. A Retry re-executes the
    /// target (and its dependent cascade) as fresh Attempts *within the current
    /// Take* — `deriveTakes` deliberately ignores this event, so only
    /// `RunRerunRequested` splits Takes. `invalidated` is the resolved cascade
    /// (target + transitive descendants); `by` is the acting principal.
    StepRetryRequested {
        target: StepId,
        invalidated: Vec<StepId>,
        by: Option<String>,
        /// As on [`RunRerunRequested`](EventPayload::RunRerunRequested): the
        /// upstream steps dragged in to regenerate expired Workspace Snapshots
        /// (ADR-0061 s5). Empty on an ordinary retry.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        widened: Vec<StepId>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// A control plane that did not launch this attempt resumed supervising
    /// it (ADR-0047 re-adoption, surfaced by ADR-0056). Same attempt, same
    /// fence, no re-execution, no budget consumed — this is the durability
    /// wedge made visible, and it must never render as a new execution.
    AttemptReadopted {
        step: StepId,
        attempt: AttemptId,
    },
    /// A rerun/retry re-armed a step while this attempt was still `Running`
    /// (ADR-0056 amendment): the attempt's input is being replaced, so it can
    /// never honestly finish and its Pod is torn down. Recorded as a fact
    /// (mirroring [`AttemptReadopted`](EventPayload::AttemptReadopted)) so the
    /// supersession is legible rather than a silently-abandoned green attempt;
    /// `by` is the acting principal (`None` only when auth is off).
    AttemptSuperseded {
        step: StepId,
        attempt: AttemptId,
        by: Option<String>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// The run's opt-in active-time `budget:` was exhausted (ADR-0047);
    /// in-flight steps were cancelled and the run fails.
    RunBudgetExhausted {
        active_ms: i64,
        budget_ms: i64,
    },
    /// An opt-in step (ADR-0058 `uses:`) was failed **fail-closed** because a
    /// shared service it depends on failed (a ready-timeout, a refused
    /// launch, a death after it was ready) or was torn down. The
    /// unbound-dependency diagnostic: `reason` names the service(s) and,
    /// where the service's failure journalled one, why it failed.
    StepServicesUnready {
        step: StepId,
        reason: String,
    },
    /// A human **pinned** this Run's Workspace Snapshots (ADR-0061 s5): keep
    /// them past the cold tier's retention TTL, for an investigation. The pin is
    /// a durable fact on the run row; this event is its audit half — who asked
    /// for the exception and when — mirroring [`GateApproved`](EventPayload::GateApproved).
    /// `by` is the acting principal (`None` only when auth is off).
    RunSnapshotsPinned {
        by: Option<String>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// A human released the pin, returning this Run's Workspace Snapshots to the
    /// ordinary TTL. Recorded for the same reason as the pin: an exception that
    /// costs storage should be attributable in both directions.
    RunSnapshotsUnpinned {
        by: Option<String>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// The fan-in merge of this step's input workspaces overwrote paths
    /// (ticket 2e1a458): two (or more) consumed inputs carried the same path
    /// with differing content, and the LAST input in declared order won
    /// (ADR-0007 — semantics, not an accident; this event only makes it
    /// loud). Appended at settle, on success and on step-classed failure
    /// alike (a collision explains failures too). `count` is authoritative;
    /// `sample` is bounded by the backend transport (≤8 paths on k8s — the
    /// full list lives in the fetch container's own log).
    ///
    /// **Forward-only**: like `MissingInputs`, a control plane rolled BACK
    /// past this variant hard-fails deserializing a run that carries it.
    WorkspaceInputCollisions {
        step: StepId,
        attempt: AttemptId,
        count: u64,
        sample: Vec<WorkspaceCollision>,
    },
    /// The backend reported an **infra condition** holding a launched attempt
    /// back — a Pod that cannot be scheduled, an image that will not pull, a
    /// volume that never mounts (ADR-0068). This is the missing channel: the
    /// step's own log stream is empty precisely *because* of this condition,
    /// so the diagnosis has nowhere else to live.
    ///
    /// **Narrative, never authoritative.** Nothing in the engine folds this
    /// variant — the retry budget, admission, and completion all ignore it, and
    /// must keep ignoring it. It exists to be read by a human.
    ///
    /// **Emitted on change, not on observation.** The observer polls far more
    /// often than it appends: one event when a condition first appears
    /// (`held_ms`/`observations` are `None`), and one when it clears or the
    /// attempt goes terminal (both `Some`). A condition that persists for forty
    /// minutes therefore costs two rows, not eighty — which matters because the
    /// run's event log is walked in full on every retry decision
    /// (`settle_failed_attempt`), so a chatty diagnostic would tax exactly the
    /// runs already in trouble.
    StepInfraCondition {
        step: StepId,
        attempt: AttemptId,
        /// The backend's machine token (`ImagePullBackOff`, `Unschedulable`, …).
        reason: String,
        /// The backend's human sentence, already redacted. `None` if it gave none.
        /// An episode is keyed by `reason`: the onset carries the first message,
        /// the closing event the latest one seen under the same reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// How long the condition held. `None` marks the onset event; `Some`
        /// marks the closing one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        held_ms: Option<i64>,
        /// How many polls observed it, onset included, on a closing event of the
        /// observer. `None` on one the scheduler wrote for a held launch
        /// ([`LaunchHold`](crate::LaunchHold)).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observations: Option<u32>,
    },
    /// Escape hatch for forward-compatible payloads not yet modelled.
    Raw(serde_json::Value),
}

impl EventPayload {
    /// Does this say who asked for a Run, or for one of the waits of `gates`:
    /// the Run's trigger record, a Rerun, a Retry, or the start of such a wait?
    pub fn tells_who_asked(&self, gates: &[&StepId]) -> bool {
        match self {
            EventPayload::Raw(v) => v["trigger"]["event"].is_object(),
            EventPayload::RunRerunRequested { .. } | EventPayload::StepRetryRequested { .. } => {
                true
            }
            EventPayload::AttemptStarted { step, .. } => gates.contains(&step),
            _ => false,
        }
    }
}

/// The condition that holds `attempt` of `step` back at the end of `events`,
/// and when it began: the last [`EventPayload::StepInfraCondition`] of the
/// attempt, when that is an onset.
pub fn open_infra_condition(
    events: &[EventKind],
    step: &StepId,
    attempt: &AttemptId,
) -> Option<(crate::InfraCondition, Timestamp)> {
    events
        .iter()
        .rev()
        .find_map(|e| match &e.kind {
            EventPayload::StepInfraCondition {
                step: s,
                attempt: a,
                reason,
                message,
                held_ms,
                ..
            } if s == step && a == attempt => Some(
                held_ms
                    .is_none()
                    .then(|| (crate::InfraCondition::new(reason, message.clone()), e.at)),
            ),
            _ => None,
        })
        .flatten()
}

/// One sampled fan-in collision with its indices resolved to step ids —
/// resolved by the scheduler through [`workspace_input_steps`](crate::workspace_input_steps) (the one
/// consumption function, ADR-0007), so the event names producers, not
/// positions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceCollision {
    pub path: String,
    /// The consumed input whose bytes won (last in declared order).
    pub winner: StepId,
    /// The consumed input whose bytes were overwritten.
    pub loser: StepId,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a 0.18.0 server's `EventPayload` reads of the two entries an
    /// approval by condition writes (ADR-0091 §2), its variants copied as
    /// they were: a 0.18.0 replica, during a rolling update or after a
    /// rollback, must read every event of a Run whose gate has a condition.
    /// It reads the decision that did not approve as a Raw entry, and an
    /// approval's `GateResolved` without the `condition` it does not know.
    #[test]
    fn a_0_18_reader_reads_what_an_approval_by_condition_writes() {
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        enum Payload018 {
            GateResolved {
                step: StepId,
                attempt: AttemptId,
                passed: bool,
                #[serde(default)]
                reason: Option<String>,
                #[serde(default)]
                deployment: Option<u64>,
                #[serde(default)]
                by: Option<String>,
                #[serde(default)]
                via: Option<Box<DelegationTrail>>,
            },
            Raw(serde_json::Value),
        }
        let condition = GateCondition {
            expression: "outputs.build.percent >= 80".into(),
            values: [("outputs.build.percent".to_string(), serde_json::json!(91))].into(),
        };
        let not_approved = GateConditionNotApproved {
            step: StepId("approve".into()),
            condition: condition.clone(),
            reason: Some("not you".into()),
        }
        .payload();
        let resolved = EventPayload::GateResolved {
            step: StepId("approve".into()),
            attempt: AttemptId("a1".into()),
            passed: true,
            reason: Some("approved by its condition".into()),
            deployment: None,
            by: None,
            via: None,
            condition: Some(condition.clone()),
        };
        for payload in [&not_approved, &resolved] {
            let wire = serde_json::to_value(payload).unwrap();
            serde_json::from_value::<Payload018>(wire.clone())
                .unwrap_or_else(|e| panic!("0.18.0 cannot read {wire}: {e}"));
        }
        // And this version reads the record back.
        let back: EventPayload =
            serde_json::from_value(serde_json::to_value(&not_approved).unwrap()).unwrap();
        assert_eq!(
            GateConditionNotApproved::from_payload(&back),
            Some(GateConditionNotApproved {
                step: StepId("approve".into()),
                condition,
                reason: Some("not you".into()),
            })
        );
    }

    /// Guards the serde alias behind the restart→rerun rename (2026-07-23): an
    /// event PERSISTED under the old tag `RunRestartRequested` must still
    /// deserialize into the renamed `RunRerunRequested` variant. The DB read
    /// path is pure serde and nothing keys SQL on the tag string, so this alias
    /// is the whole zero-migration contract — do not drop
    /// `#[serde(alias = "RunRestartRequested")]` without a data migration.
    #[test]
    fn legacy_run_restart_requested_tag_deserializes_as_rerun() {
        let legacy = serde_json::json!({
            "RunRestartRequested": { "target": "b", "invalidated": ["b"], "by": null }
        });
        let payload: EventPayload =
            serde_json::from_value(legacy).expect("legacy tag deserializes via alias");
        match payload {
            EventPayload::RunRerunRequested {
                target,
                invalidated,
                by,
                widened,
                ..
            } => {
                assert_eq!(target, StepId("b".into()));
                assert_eq!(invalidated, vec![StepId("b".into())]);
                assert_eq!(by, None);
                // A pre-ADR-0061 event carries no `widened` key at all; the
                // `#[serde(default)]` is what keeps the read path zero-migration.
                assert!(widened.is_empty());
            }
            other => panic!("expected RunRerunRequested, got {other:?}"),
        }
    }

    /// ADR-0064 / ticket 4cf03d7: `AttemptFinished` gained `cause`, and the
    /// events table replays rows written before it existed. A literal
    /// pre-`cause` JSON row must still deserialize (with `cause: None`) —
    /// kills removing the field's `#[serde(default)]`, which would make every
    /// replay of an old run's log fail at the first finished attempt.
    #[test]
    fn attempt_finished_without_cause_still_deserializes() {
        let old = r#"{"AttemptFinished":{"step":"build","attempt":"a1","failure":{"Infra":{"never_started":false}}}}"#;
        let payload: EventPayload = serde_json::from_str(old).expect("pre-cause row deserializes");
        match payload {
            EventPayload::AttemptFinished {
                step,
                attempt,
                failure,
                cause,
                exit_code,
                allowed_failure,
            } => {
                assert_eq!(step, StepId("build".into()));
                assert_eq!(exit_code, None);
                assert!(!allowed_failure);
                assert_eq!(attempt, AttemptId("a1".into()));
                assert_eq!(
                    failure,
                    Some(FailureKind::Infra {
                        never_started: false
                    })
                );
                assert_eq!(cause, None, "an old row simply has no recorded cause");
            }
            other => panic!("expected AttemptFinished, got {other:?}"),
        }
    }

    /// And a cause that IS recorded survives the round-trip — kills a
    /// `skip_serializing` (unconditional) mutation that would accept the cause
    /// in memory and lose it in the persisted event.
    #[test]
    fn attempt_finished_cause_round_trips() {
        let payload = EventPayload::AttemptFinished {
            step: StepId("build".into()),
            attempt: AttemptId("a2".into()),
            failure: Some(FailureKind::Infra {
                never_started: false,
            }),
            cause: Some("cold tier refused: connection refused".into()),
            exit_code: None,
            allowed_failure: false,
        };
        let json = serde_json::to_string(&payload).unwrap();
        let back: EventPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(back, payload);
    }

    /// An allowed failure rides `AttemptFinished` as two additive
    /// fields. They round-trip, and they are absent from the JSON when unset,
    /// so a log written by this server for an ordinary failure is byte for
    /// byte what an older one wrote.
    #[test]
    fn attempt_finished_allowed_failure_is_additive() {
        let allowed = EventPayload::AttemptFinished {
            step: StepId("lint".into()),
            attempt: AttemptId("a1".into()),
            failure: Some(FailureKind::Step),
            cause: None,
            exit_code: Some(1),
            allowed_failure: true,
        };
        let json = serde_json::to_value(&allowed).unwrap();
        assert_eq!(json["AttemptFinished"]["exit_code"], 1);
        assert_eq!(json["AttemptFinished"]["allowed_failure"], true);
        assert_eq!(
            serde_json::from_value::<EventPayload>(json.clone()).unwrap(),
            allowed
        );

        let plain = EventPayload::AttemptFinished {
            step: StepId("lint".into()),
            attempt: AttemptId("a1".into()),
            failure: Some(FailureKind::Step),
            cause: None,
            exit_code: None,
            allowed_failure: false,
        };
        let plain_json = serde_json::to_value(&plain).unwrap();
        assert!(plain_json["AttemptFinished"].get("exit_code").is_none());
        assert!(plain_json["AttemptFinished"]
            .get("allowed_failure")
            .is_none());
    }

    /// ADR-0074 removed the Deployment record, but events it journalled stay
    /// in the log and must still replay: a `GateResolved` carrying the
    /// Deployment it waited on, and an attempt failed with the retired
    /// `DeploymentRequestIncomplete` (read back as `Step`).
    #[test]
    fn events_from_the_deployment_record_still_decode() {
        let gate: EventPayload = serde_json::from_value(serde_json::json!({
            "GateResolved": {
                "step": "live", "attempt": "a1", "passed": true,
                "reason": "live", "deployment": 42
            }
        }))
        .expect("an old GateResolved decodes");
        assert!(matches!(
            gate,
            EventPayload::GateResolved {
                deployment: Some(42),
                passed: true,
                ..
            }
        ));
        let failed: FailureKind =
            serde_json::from_value(serde_json::json!("DeploymentRequestIncomplete"))
                .expect("the retired failure kind decodes");
        assert_eq!(failed, FailureKind::Step);
    }
}
