//! The `step.admit` PolicyCheckpoint's input (ADR-0075 §2, §3): consulted at
//! every launch of a Step, before any credential is used or the Pod is
//! created. Only `deny` is evaluated. In a Run no Environment governs, the
//! Environment's fields are absent and no built-in rule applies.
//!
//! The Environment's launch-time re-check (allowed refs, the approver set
//! recorded at release, the maximum approval age) and the cloud identities
//! withheld before the gate are a built-in rule at this checkpoint
//! ([`launch_recheck`](crate::environment_rules::launch_recheck)).

use crate::policy_struct;
use crate::run_create::{
    ForgeToken, Org, Origin, Project, MAX_GATES, MAX_IDENTITIES, MAX_ORIGIN, MAX_SECRETS,
    MAX_SECRET_INPUTS,
};
use crate::schema::{Capped, Schema, Timestamp};

pub const CHECKPOINT: &str = "step.admit";
pub const SCHEMA_VERSION: u32 = 1;

/// The most approvers one release lists.
pub const MAX_APPROVERS: usize = 64;

policy_struct! {
    pub struct AdmittedStep {
        pub id: String,
        pub image: String,
        pub deploy: bool,
        pub secrets: Capped<String, MAX_SECRETS>,
        /// The names in `secrets` whose entry has `env: true`: each is an
        /// environment variable of the Step as well as a file. Absent from
        /// inputs recorded before it existed, so a rule reads it as
        /// `has(step.env_secrets) && 'NAME' in step.env_secrets`.
        pub env_secrets: Option<Capped<String, MAX_SECRETS>>,
        /// The Run's secret inputs the Step names in `secrets:`, by input name.
        /// Absent from inputs recorded before it existed, so a rule reads it
        /// as `has(step.secret_inputs) && 'NAME' in step.secret_inputs`.
        pub secret_inputs: Option<Capped<String, MAX_SECRET_INPUTS>>,
        /// The cloud identities the Step asks for by name (`identities:`).
        /// Absent from inputs recorded before it existed, so a rule reads it
        /// as `has(step.identities) && 'NAME' in step.identities`.
        pub identities: Option<Capped<String, MAX_IDENTITIES>>,
        /// The target of each cloud identity the Step names one for, as
        /// `<identity>/<target>`, such as `ecr-push/data`. Absent from inputs
        /// recorded before it existed, so a rule reads it as
        /// `has(step.identity_targets) && 'NAME/TARGET' in step.identity_targets`.
        pub identity_targets: Option<Capped<String, MAX_IDENTITIES>>,
        /// Which of `identities` the Step may have before anyone approves the
        /// Run, as an org admin marked them when the Run was created. Absent
        /// from inputs recorded before it existed, so a rule reads it as
        /// `has(step.identities_before_approval) && 'NAME' in step.identities_before_approval`.
        pub identities_before_approval: Option<Capped<String, MAX_IDENTITIES>>,
        pub forge_token: Option<ForgeToken>,
        /// The sandbox the Step asks for (`security.sandbox`), e.g.
        /// `rootless-buildkit`. Absent when it asks for none, and from
        /// inputs recorded before it existed.
        pub sandbox: Option<String>,
        /// The Step asks for the Run's registry credential
        /// (`registry_auth: true`). Absent from inputs recorded before it
        /// existed, so a rule reads it as
        /// `has(step.registry_auth) && step.registry_auth`.
        pub registry_auth: Option<bool>,
        /// The Step uses the Environment's authority: it declares secrets,
        /// asks for a cloud identity, requests a governed grant or a raw
        /// overlay, is a deploy Step, or asks for `forge_token: write`.
        pub uses_environment_authority: bool,
        pub origin: Capped<Origin, MAX_ORIGIN>,
        /// The Step's `allow_failure`: the exit codes with which its failure
        /// does not fail the Run. Absent when the Step has none
        /// and from inputs recorded before it existed, so a rule reads it as
        /// `has(step.allow_failure)`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub allow_failure: Option<AllowFailure>,
        /// The Check lane the Step counts toward: its failure fails that
        /// lane and not the Run. Absent for a Step of the default lane and
        /// from inputs recorded before it existed, so a rule reads it as
        /// `has(step.check_lane) && step.check_lane == "advisory"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub check_lane: Option<String>,
    }
}

/// The most exit codes an [`AllowFailure`] lists: every code a Step may
/// allow.
pub const MAX_ALLOWED_EXIT_CODES: usize = scarab_pipeline::MAX_ALLOWED_EXIT_CODE as usize;

policy_struct! {
    /// A Step's `allow_failure`.
    pub struct AllowFailure {
        /// The Step wrote `exit_codes: any`.
        pub any: bool,
        /// The exit codes that are allowed, in ascending order: every code
        /// from 1 to 125 when `any` is true. A rule asks
        /// `1 in step.allow_failure.exit_codes`.
        pub exit_codes: Capped<i64, MAX_ALLOWED_EXIT_CODES>,
    }
}

policy_struct! {
    pub struct AdmittedRun {
        pub id: String,
        /// The Run's symbolic ref, when it is Environment-governed.
        pub r#ref: Option<String>,
        /// The Run's Environment, when one governs it.
        pub environment: Option<String>,
    }
}

policy_struct! {
    /// The Run's Environment as it is now.
    pub struct EnvironmentNow {
        pub has_approvers: bool,
        /// The Run's ref is still allowed.
        pub ref_allowed: bool,
        pub max_approval_age_s: u64,
    }
}

policy_struct! {
    /// One Environment approval gate upstream of the Step.
    pub struct UpstreamApproval {
        pub gate: String,
        /// Absent while the gate has not released.
        pub released_at: Option<Timestamp>,
        /// The handles of the approver set the gate's approvals met, when
        /// recorded.
        pub approvers: Capped<String, MAX_APPROVERS>,
        /// Their Principal ids, in the same order. Absent from inputs
        /// recorded before it existed.
        pub approver_ids: Option<Capped<String, MAX_APPROVERS>>,
        pub required: Option<u64>,
    }
}

policy_struct! {
    /// The root: each field is a CEL variable.
    pub struct StepAdmitInput {
        pub org: Org,
        pub project: Project,
        pub step: AdmittedStep,
        /// The Attempt being launched, from 1.
        pub attempt: u64,
        pub run: AdmittedRun,
        /// The Run's Environment as it is now; absent when none governs it.
        pub environment: Option<EnvironmentNow>,
        /// The Environment approval gates upstream of the Step, in Pipeline
        /// order.
        pub approvals: Capped<UpstreamApproval, MAX_GATES>,
        pub time: Timestamp,
    }
}

pub fn schema() -> Schema {
    Schema::for_root::<StepAdmitInput>(CHECKPOINT, SCHEMA_VERSION)
}
