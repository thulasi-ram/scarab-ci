//! A PolicyDecision (ADR-0075 §9): what one consultation of the engine
//! decided, Policy by Policy. The evaluator and the built-in rules make
//! them; the PolicyStore records them.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ir::Level;
use crate::policy::{Checkpoint, Mode};

/// One Policy's part in a decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PolicyOutcome {
    /// The Policy's `match` did not select this consultation.
    NotMatched,
    /// Matched, and no rule's `when` held.
    Passed,
    /// An enforced Policy denied, with these messages.
    Denied { messages: Vec<String> },
    /// An audit-mode Policy would have denied; nothing was enforced.
    WouldDeny { messages: Vec<String> },
    /// A rule could not be evaluated. In `enforce` mode this denies.
    Error { message: String },
    /// A built-in Environment rule added the Environment's approval gate
    /// `gate` in front of Steps `fronts` (ADR-0078 §2). Allows.
    GateAdded { gate: String, fronts: Vec<String> },
    /// A built-in rule's requirement is not met yet: a gate does not release
    /// until it is (ADR-0075 §5). Neither allows nor denies the decision.
    Requires { messages: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyResult {
    pub policy_id: String,
    pub version: u64,
    pub name: String,
    pub level: Level,
    pub mode: Mode,
    pub outcome: PolicyOutcome,
    /// Set only by the built-in launch-time re-check at `step.admit`: no
    /// Environment approval gate upstream admits the Step, so it gets no
    /// cloud identity credentials and its Cache uses the ref's scope. Recorded so
    /// a redelivered launch of the same Attempt acts on it too (git-bug
    /// 7c2514a). Absent from every other result and from older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_approval: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecisionOutcome {
    Allow,
    Deny { messages: Vec<String> },
}

/// One consultation of the engine (ADR-0075 §9).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PolicyDecision {
    pub checkpoint: Checkpoint,
    pub schema_version: u32,
    /// The input itself, as evaluated.
    pub input: Value,
    pub policy_set_digest: String,
    /// One per Policy at this checkpoint, matched or not, in the order given.
    pub results: Vec<PolicyResult>,
    pub outcome: DecisionOutcome,
}

impl PolicyDecision {
    pub fn is_denied(&self) -> bool {
        matches!(self.outcome, DecisionOutcome::Deny { .. })
    }

    /// The deny messages; empty when allowed.
    pub fn messages(&self) -> &[String] {
        match &self.outcome {
            DecisionOutcome::Allow => &[],
            DecisionOutcome::Deny { messages } => messages,
        }
    }

    /// What enforced requirements still lack ([`PolicyOutcome::Requires`]);
    /// empty when every requirement is met.
    pub fn unmet_requirements(&self) -> Vec<String> {
        self.results
            .iter()
            .filter(|r| r.mode == Mode::Enforce)
            .flat_map(|r| match &r.outcome {
                PolicyOutcome::Requires { messages } => messages.clone(),
                _ => Vec::new(),
            })
            .collect()
    }

    /// The deny messages, each with the Policy or built-in rule it came
    /// from, as a refusal shows them.
    pub fn attributed_messages(&self) -> Vec<String> {
        let mut messages = Vec::new();
        for r in self.results.iter().filter(|r| r.mode == Mode::Enforce) {
            match &r.outcome {
                PolicyOutcome::Denied { messages: m } => {
                    messages.extend(m.iter().map(|m| format!("policy `{}`: {m}", r.name)))
                }
                PolicyOutcome::Error { message } => {
                    messages.push(format!("policy `{}`: {message}", r.name))
                }
                _ => {}
            }
        }
        messages
    }
}

impl PolicyDecision {
    /// Whether any Policy's `match` selected this consultation.
    pub fn any_matched(&self) -> bool {
        self.results
            .iter()
            .any(|r| r.outcome != PolicyOutcome::NotMatched)
    }
}
