//! The commit status Scarab publishes on a forge.

use serde::{Deserialize, Serialize};

/// A commit-status / check result to publish back to the forge. Pitched at
/// commit-status level — the capability *both* forges guarantee (ADR-0046);
/// an adapter may enrich internally (e.g. GitHub Checks) without the port
/// knowing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub context: String,
    pub state: StatusState,
    /// The deep-link back to the Scarab run — **required** (ADR-0046): a
    /// status without a way back to its run is a dead end in the PR.
    pub target_url: String,
    /// One line shown beside the status. An adapter caps it at
    /// [`STATUS_DESCRIPTION_MAX`] chars ([`cap_status_description`]); `None`
    /// sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The state of a published [`Status`]. These four are the canonical, forge-
/// agnostic commit-status states; an adapter maps them to its vendor's wire
/// strings (which, for GitHub, happen to match [`StatusState::as_wire`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatusState {
    Pending,
    Success,
    Failure,
    Error,
}

impl StatusState {
    /// The canonical lowercase wire token for this state.
    pub fn as_wire(&self) -> &'static str {
        match self {
            StatusState::Pending => "pending",
            StatusState::Success => "success",
            StatusState::Failure => "failure",
            StatusState::Error => "error",
        }
    }

    /// Parse a canonical wire token back to a state.
    pub fn from_wire(s: &str) -> Option<StatusState> {
        Some(match s {
            "pending" => StatusState::Pending,
            "success" => StatusState::Success,
            "failure" => StatusState::Failure,
            "error" => StatusState::Error,
            _ => return None,
        })
    }

    /// True once the state is settled (no longer `Pending`).
    pub fn is_terminal(&self) -> bool {
        !matches!(self, StatusState::Pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_state_wire_mapping_round_trips() {
        for state in [
            StatusState::Pending,
            StatusState::Success,
            StatusState::Failure,
            StatusState::Error,
        ] {
            assert_eq!(StatusState::from_wire(state.as_wire()), Some(state));
        }
        assert_eq!(StatusState::from_wire("bogus"), None);
    }

    #[test]
    fn only_pending_is_non_terminal() {
        assert!(!StatusState::Pending.is_terminal());
        assert!(StatusState::Success.is_terminal());
        assert!(StatusState::Failure.is_terminal());
        assert!(StatusState::Error.is_terminal());
    }
}
