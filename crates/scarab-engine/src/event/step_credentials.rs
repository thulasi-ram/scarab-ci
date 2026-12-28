//! What an Attempt of a Step was given: the record its launch leaves on the
//! Run's event log, and how it is read back. A launch spec makes one with
//! [`StepSpec::credentials_given`](crate::StepSpec::credentials_given).
//!
//! A record is an [`EventPayload::Raw`] entry, not a variant of its own, for
//! the reason a [`StepWithheld`](crate::StepWithheld) is one: a server built
//! before a new variant could not read the Run.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::{EventKind, EventPayload};
use crate::{AttemptId, StepId};

/// The `event` of the [`EventPayload::Raw`] entry a [`StepCredentials`] is.
const STEP_CREDENTIALS: &str = "StepCredentials";

/// The credentials an Attempt of a Step was launched with, by name: an audit
/// record on the Run's event log, which everyone who can view the Run reads.
/// It never holds a value. A launch tried again may leave a second record of
/// its Attempt, and the last one counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepCredentials {
    pub step: String,
    pub attempt: String,
    /// The secrets, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cloud_identities: Vec<GivenCloudIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_token: Option<GivenForgeToken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_credential: Option<GivenRegistryCredential>,
}

/// A cloud identity a Step was given a credential for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GivenCloudIdentity {
    pub name: String,
    /// The subject of its credentials, which the cloud's own log shows.
    pub id: String,
    /// The identity's target the credential is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// The forge token a Step was given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GivenForgeToken {
    /// The one repository it is for, `<owner>/<name>`.
    pub repository: String,
    /// `read` or `write`: what was given, not what the Step asks for.
    pub access: String,
    /// Made for this launch. `false`: the connection's long-lived token.
    pub minted: bool,
}

/// The registry credential a Step was given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GivenRegistryCredential {
    /// `secret` (a `REGISTRY_AUTH` secret), `forge` (the forge's own
    /// registry), or `placement_profile` (the operator's).
    pub source: String,
}

impl StepCredentials {
    /// The event-log entry that records it: its fields beside `event` and
    /// `v`, the version of their meaning.
    pub fn payload(&self) -> EventPayload {
        let mut entry = serde_json::json!(self);
        entry["event"] = STEP_CREDENTIALS.into();
        entry["v"] = 1.into();
        EventPayload::Raw(entry)
    }

    fn from_payload(payload: &EventPayload) -> Option<Self> {
        match payload {
            EventPayload::Raw(v) if v["event"] == STEP_CREDENTIALS => {
                serde_json::from_value(v.clone()).ok()
            }
            _ => None,
        }
    }
}

/// What every Attempt of a Run was given, read once from its event log.
#[derive(Debug, Default)]
pub struct StepCredentialsLog {
    by_attempt: HashMap<(String, String), StepCredentials>,
}

impl StepCredentialsLog {
    pub fn from_events(events: &[EventKind]) -> Self {
        Self {
            by_attempt: events
                .iter()
                .filter_map(|e| StepCredentials::from_payload(&e.kind))
                .map(|given| ((given.step.clone(), given.attempt.clone()), given))
                .collect(),
        }
    }

    /// The last record of Attempt `attempt` of `step`; `None` when it got
    /// nothing, or was launched by a server from before the record.
    pub fn of_attempt(&self, step: &StepId, attempt: &AttemptId) -> Option<&StepCredentials> {
        self.by_attempt.get(&(step.0.clone(), attempt.0.clone()))
    }
}
