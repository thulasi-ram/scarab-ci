//! The `gate.resolve` PolicyCheckpoint's input (ADR-0075 §2): consulted when
//! someone approves a `manual` gate, before the approval is recorded, and
//! again for each approval when the wait timer of an Environment approval
//! gate runs out, before the gate releases. Consulted too when a gate's
//! `approve_when` is true (ADR-0091 §2): then the input has no `actor`, and
//! `condition` holds the condition and the values it read.
//!
//! Only `deny` is evaluated here for now; `require_approval` and
//! `require_step_up` are refused when a Policy is saved. The Environment's
//! release rules (who may approve an Environment approval gate, how many
//! approvals, the wait timer) are a built-in rule at this checkpoint
//! ([`gate_release`](crate::environment_rules::gate_release)).

use crate::run_create::{GateKind, Org, Origin, Project, MAX_ORIGIN, MAX_STEPS};
use crate::schema::{Capped, FreeText, Schema, Timestamp};
use crate::{policy_enum, policy_struct};

pub const CHECKPOINT: &str = "gate.resolve";
pub const SCHEMA_VERSION: u32 = 1;

/// The most approvals one wait of a gate lists.
pub const MAX_APPROVALS: usize = 64;

/// The most values a gate condition's input lists.
pub const MAX_CONDITION_READS: usize = 64;

policy_enum! {
    /// What the actor asks of the gate. Only `release` is consulted today: a
    /// reject is never held (ADR-0075 §5).
    pub enum Verdict {
        Release => "release",
    }
}

policy_struct! {
    pub struct GateUnderResolve {
        pub id: String,
        pub kind: GateKind,
        pub origin: Capped<Origin, MAX_ORIGIN>,
        /// The gate is an Environment approval gate: a Step after it uses
        /// the Environment's authority, so releasing it needs the
        /// Environment's approvers.
        pub environment_approval_gate: bool,
        /// The ids of the Steps that need it, directly.
        pub dependents: Capped<String, MAX_STEPS>,
    }
}

policy_struct! {
    pub struct Actor {
        /// The acting Principal's handle (`github:alice`).
        pub principal: String,
        /// The acting Principal's id. Absent from inputs recorded before it
        /// existed.
        pub principal_id: Option<String>,
    }
}

policy_struct! {
    /// One value a gate condition read.
    pub struct ConditionRead {
        /// Where it read it: `outputs.coverage.percent`,
        /// `run.steps.trivy.status`.
        pub read: String,
        /// The value, as JSON text: `91.2`, `"succeeded"`.
        pub value: FreeText,
    }
}

policy_struct! {
    /// A gate's `approve_when`, true when the gate was reached.
    pub struct GateCondition {
        /// The condition as written.
        pub expression: FreeText,
        /// The values it read.
        pub values: Capped<ConditionRead, MAX_CONDITION_READS>,
    }
}

policy_struct! {
    pub struct GateRun {
        pub id: String,
        /// The Run's symbolic ref, when it is Environment-governed.
        pub r#ref: Option<String>,
        /// The Run's Environment, when its Pipeline names one.
        pub environment: Option<String>,
        /// The handle of the Principal who started the Run: who dispatched
        /// it, or the Principal the forge account that pushed or opened the
        /// pull request is linked to. Absent when the Run names no
        /// Principal (a cron or follow-up Run, a forge account linked to
        /// none), and from Runs and inputs recorded before it existed.
        pub started_by: Option<String>,
        /// Its id, as `actor.principal_id` names the approver's.
        pub started_by_id: Option<String>,
        /// The handle of the Principal whose Rerun began the Run's current
        /// Take: the latest Rerun. Absent when no person has rerun the Run,
        /// when authentication is off, and from inputs recorded before it
        /// existed. A Retry does not change it.
        pub restarted_by: Option<String>,
        /// Its id.
        pub restarted_by_id: Option<String>,
    }
}

policy_struct! {
    /// The root: each field is a CEL variable.
    pub struct GateResolveInput {
        pub org: Org,
        pub project: Project,
        pub gate: GateUnderResolve,
        pub verdict: Verdict,
        /// Who approves. Absent when the gate's condition approves it, and
        /// `condition` is set instead.
        pub actor: Option<Actor>,
        /// The gate's `approve_when` and the values it read, when the
        /// condition approves the gate. Absent for a person's approval.
        pub condition: Option<GateCondition>,
        /// The handles of the Principals who have approved in the gate's
        /// current wait, this approval included.
        pub approvals: Capped<String, MAX_APPROVALS>,
        /// Their ids, in the same order. Absent from inputs recorded before
        /// it existed.
        pub approval_ids: Option<Capped<String, MAX_APPROVALS>>,
        pub run: GateRun,
        pub time: Timestamp,
    }
}

pub fn schema() -> Schema {
    Schema::for_root::<GateResolveInput>(CHECKPOINT, SCHEMA_VERSION)
}
