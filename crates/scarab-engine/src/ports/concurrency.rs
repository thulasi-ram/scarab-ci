//! A concurrency group's terms (ADR-0011, 0032, 0092), as
//! [`AdmissionStore`](super::AdmissionStore) stores them: the policy a Run of
//! the group holds, and where a Run of a `replace-waiting` group was stopped
//! when a newer Run replaced it.

use serde::{Deserialize, Serialize};

/// How a concurrency group admits a new run when its single slot is already
/// held by another active run (ADR-0011, 0032).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConcurrencyPolicy {
    /// Wait: the new run stays Pending until the holder has ended and its
    /// step Pods are gone (serialize).
    Queue,
    /// Cancel the in-progress holder, then the new run takes the slot.
    CancelInProgress,
    /// Cancel every older run of the group that also holds this policy and
    /// has not reached its commit point (ADR-0092); wait for the rest.
    ReplaceWaiting,
}

/// Where a Run was stopped when a newer Run of its `replace-waiting` group
/// replaced it (ADR-0092 §5). Nothing had deployed in any of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplacedWhile {
    /// Still `Pending`: it had not started.
    Queued,
    /// A `manual` gate of it was waiting for a person.
    AwaitingApproval,
    /// Steps before its commit point were running.
    BeforeCommitPoint,
}

impl ReplacedWhile {
    /// Wire token stored on the run.
    pub fn as_str(self) -> &'static str {
        match self {
            ReplacedWhile::Queued => "queued",
            ReplacedWhile::AwaitingApproval => "awaiting_approval",
            ReplacedWhile::BeforeCommitPoint => "before_commit_point",
        }
    }

    /// Parse the wire token; `None` for anything else.
    pub fn from_wire(s: &str) -> Option<ReplacedWhile> {
        match s {
            "queued" => Some(ReplacedWhile::Queued),
            "awaiting_approval" => Some(ReplacedWhile::AwaitingApproval),
            "before_commit_point" => Some(ReplacedWhile::BeforeCommitPoint),
            _ => None,
        }
    }
}

impl ConcurrencyPolicy {
    /// Wire token stored on the run.
    pub fn as_str(self) -> &'static str {
        match self {
            ConcurrencyPolicy::Queue => "queue",
            ConcurrencyPolicy::CancelInProgress => "cancel-in-progress",
            ConcurrencyPolicy::ReplaceWaiting => "replace-waiting",
        }
    }

    /// Whether a holder stored with this policy keeps the slot after it ends
    /// until its step Pods are gone: the next Run must not deploy beside a
    /// Pod that is still stopping. A `cancel-in-progress` holder gives it up
    /// at once, which is what the policy asks for.
    pub fn keeps_slot_for_step_pods(self) -> bool {
        self != ConcurrencyPolicy::CancelInProgress
    }

    /// Parse the wire token; anything unrecognized defaults to the safe `Queue`.
    pub fn from_wire(s: &str) -> ConcurrencyPolicy {
        match s {
            "cancel-in-progress" => ConcurrencyPolicy::CancelInProgress,
            "replace-waiting" => ConcurrencyPolicy::ReplaceWaiting,
            _ => ConcurrencyPolicy::Queue,
        }
    }
}
