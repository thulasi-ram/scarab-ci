//! What a Step was given less of than its Pipeline declared (git-bug
//! 869e9e3): secrets it declares, an OIDC token's Environment, forge write
//! access, a registry credential, results or artifacts it wrote that were
//! not collected, `resources:` the operator's config replaced. Scarab never does this silently: the launch
//! logs a warning naming the Run and the Step, and the Run page shows the
//! reason on the Step and in a roll-up for the Run.
//!
//! A decision made from state read at that moment (the server's OIDC limit,
//! an approval, an org's trust in a library, a forge call, the secret store)
//! is recorded where it is made, as a [`StepWithheld`] on the Run's event log
//! ([`record`]: a launch decorator in the server, or the scheduler at settle).
//! A decision the stored Run already says (its deploy context, a Step's stored
//! spec) is derived when the Run is read, and not recorded.
//!
//! A record is an [`EventPayload::Raw`] entry, `{event: "StepWithheld", step,
//! attempt, kind, cause, reason}`, not a variant of its own: the events table
//! is decoded strictly, so a server built before a new variant fails to read
//! every event of a Run that carries one (its fold, its retry decisions, its
//! Run page). It reads a Raw entry as one, and ignores it.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::{AttemptId, EventKind, EventPayload, StepId};

/// The `event` of the [`EventPayload::Raw`] entry a [`StepWithheld`] is.
pub const STEP_WITHHELD: &str = "StepWithheld";

/// The most bytes of a reason the log keeps: a reason quotes names from the
/// Pipeline file, and everyone who can view the Run reads it.
const REASON_MAX_BYTES: usize = 1024;

/// What a Step was given less of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithheldKind {
    /// Secrets the Step declares in `secrets:`.
    Secrets,
    /// The Step's OIDC token, or the Environment in its subject.
    OidcToken,
    /// The access the Step's `forge_token:` asks for.
    ForgeToken,
    /// The registry credential of a `registry_auth` Step.
    RegistryCredential,
    /// The results the Step writes to `/scarab/results`.
    Results,
    /// The files the Step's `artifacts:` globs publish.
    Artifacts,
    /// The `resources:` the Step declares.
    Resources,
}

impl WithheldKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Secrets => "secrets",
            Self::OidcToken => "oidc_token",
            Self::ForgeToken => "forge_token",
            Self::RegistryCredential => "registry_credential",
            Self::Results => "results",
            Self::Artifacts => "artifacts",
            Self::Resources => "resources",
        }
    }
}

/// Why a Step was given less.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithheldCause {
    /// The Run is treated as code from a fork: a fork's pull request, or a
    /// run started at a commit rather than a branch or tag.
    ForkCode,
    /// The Run names no Environment.
    NoEnvironment,
    /// No approval admits the Step yet (or the one that did went stale).
    BeforeApproval,
    /// The value is not set in any scope the Step reads.
    NotSet,
    /// What the Step gets is shorter or smaller than it asks for.
    Capped,
    /// The forge could not give it at this launch.
    Unavailable,
    /// The Step's library is not trusted with it, or the Step is the
    /// repository's own.
    NotTrusted,
    /// The Run's ref is unknown.
    NoRef,
    /// A file the Step wrote was not read: not named `<name>.json`, or not
    /// valid JSON.
    Skipped,
    /// A glob the Step declares matched no file it wrote.
    NoMatch,
    /// A file the Step wrote could not be read.
    Unreadable,
    /// This server is not set up to collect it.
    NotCollected,
    /// The operator's config replaced what the Step declares.
    Overridden,
    /// Larger than the server takes.
    TooLarge,
}

impl WithheldCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ForkCode => "fork_code",
            Self::NoEnvironment => "no_environment",
            Self::BeforeApproval => "before_approval",
            Self::NotSet => "not_set",
            Self::Capped => "capped",
            Self::Unavailable => "unavailable",
            Self::NotTrusted => "not_trusted",
            Self::NoRef => "no_ref",
            Self::Skipped => "skipped",
            Self::NoMatch => "no_match",
            Self::Unreadable => "unreadable",
            Self::NotCollected => "not_collected",
            Self::Overridden => "overridden",
            Self::TooLarge => "too_large",
        }
    }

    /// A cause that can differ from one Attempt to the next (a forge call
    /// that failed, a secret set since). Any other is the same decision at
    /// every Attempt.
    pub fn varies_by_attempt(self) -> bool {
        matches!(
            self,
            Self::Unavailable
                | Self::NotSet
                | Self::Skipped
                | Self::NoMatch
                | Self::Unreadable
                | Self::TooLarge
        )
    }
}

/// One thing a Step was given less of: what (`kind`), why (`cause`, a
/// machine token) and the sentence the Run page shows (`reason`). `kind` and
/// `cause` are text, so a server that predates a value still reads the
/// record and shows it as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Withheld {
    pub kind: String,
    pub cause: String,
    /// Names only from the Pipeline file (secret names, step ids, the
    /// Environment's name) and fixed wording: never a host, a token, a
    /// library's source or a store's error.
    pub reason: String,
}

impl Withheld {
    pub fn new(kind: WithheldKind, cause: WithheldCause, reason: impl Into<String>) -> Self {
        let mut reason = reason.into();
        if reason.len() > REASON_MAX_BYTES {
            let mut end = REASON_MAX_BYTES;
            while !reason.is_char_boundary(end) {
                end -= 1;
            }
            reason.truncate(end);
        }
        Self {
            kind: kind.as_str().to_string(),
            cause: cause.as_str().to_string(),
            reason,
        }
    }

    pub fn is(&self, kind: WithheldKind, cause: WithheldCause) -> bool {
        self.kind == kind.as_str() && self.cause == cause.as_str()
    }

    /// The cause, when this server knows it.
    pub fn known_cause(&self) -> Option<WithheldCause> {
        use WithheldCause::*;
        [
            ForkCode,
            NoEnvironment,
            BeforeApproval,
            NotSet,
            Capped,
            Unavailable,
            NotTrusted,
            NoRef,
            Skipped,
            NoMatch,
            Unreadable,
            NotCollected,
            Overridden,
            TooLarge,
        ]
        .into_iter()
        .find(|c| c.as_str() == self.cause)
    }
}

/// That an Attempt of a Step was launched with `withheld` given less.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepWithheld {
    pub step: StepId,
    pub attempt: AttemptId,
    pub withheld: Withheld,
}

impl StepWithheld {
    /// The event-log entry that records it.
    pub fn payload(&self) -> EventPayload {
        EventPayload::Raw(serde_json::json!({
            "event": STEP_WITHHELD,
            "step": self.step.0,
            "attempt": self.attempt.0,
            "kind": self.withheld.kind,
            "cause": self.withheld.cause,
            "reason": self.withheld.reason,
        }))
    }

    /// The record `payload` is, or `None` for any other entry.
    fn from_payload(payload: &EventPayload) -> Option<Self> {
        let EventPayload::Raw(v) = payload else {
            return None;
        };
        if v["event"] != STEP_WITHHELD {
            return None;
        }
        let text = |k: &str| v[k].as_str().map(str::to_string);
        Some(Self {
            step: StepId(text("step")?),
            attempt: AttemptId(text("attempt")?),
            withheld: Withheld {
                kind: text("kind")?,
                cause: text("cause")?,
                reason: text("reason")?,
            },
        })
    }
}

/// The [`StepWithheld`] records of a Run's event log, by Step and Attempt,
/// each once, in log order. A redelivered launch of the same Attempt may
/// record the same thing again; it is read once.
#[derive(Debug, Default)]
pub struct WithheldLog {
    by_attempt: HashMap<(String, String), Vec<Withheld>>,
}

impl WithheldLog {
    pub fn from_events(events: &[EventKind]) -> Self {
        let mut log = Self::default();
        for r in events
            .iter()
            .filter_map(|e| StepWithheld::from_payload(&e.kind))
        {
            let list = log.by_attempt.entry((r.step.0, r.attempt.0)).or_default();
            if !list.contains(&r.withheld) {
                list.push(r.withheld);
            }
        }
        log
    }

    /// What Attempt `attempt` of `step` was launched without.
    pub fn of_attempt(&self, step: &StepId, attempt: &AttemptId) -> &[Withheld] {
        self.by_attempt
            .get(&(step.0.clone(), attempt.0.clone()))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Whether `record` is in the log already.
    pub fn holds(&self, record: &StepWithheld) -> bool {
        self.of_attempt(&record.step, &record.attempt)
            .contains(&record.withheld)
    }
}

/// Append each of `records` (all of Run `run`) to its event log in `db`,
/// unless the log holds it already (a redelivered launch or settle of the
/// same Attempt). Best effort, as a narrative entry is: a failed read or
/// append is logged, never returned, so the caller's launch or settle goes
/// on. Returns the records that were not in the log, so the caller logs each
/// once.
pub async fn record(
    db: &dyn crate::Db,
    run: &crate::RunId,
    records: Vec<StepWithheld>,
    at: crate::Timestamp,
) -> Vec<StepWithheld> {
    if records.is_empty() {
        return records;
    }
    let held = match db.events(run).await {
        Ok(events) => Some(WithheldLog::from_events(&events)),
        Err(e) => {
            tracing::warn!(run = %run.0, error = %e, "reading a Run's event log to record what a step is withheld failed");
            None
        }
    };
    let new: Vec<StepWithheld> = records
        .into_iter()
        .filter(|r| !held.as_ref().is_some_and(|l| l.holds(r)))
        .collect();
    for r in &new {
        let appended = db
            .append_event(&EventKind {
                version: crate::EVENT_VERSION,
                run: run.clone(),
                kind: r.payload(),
                at,
            })
            .await;
        if let Err(e) = appended {
            tracing::warn!(run = %run.0, step = %r.step.0, error = %e, "recording what a step is withheld failed; the Run page does not show it");
        }
    }
    new
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RunId, Timestamp};

    fn entry(kind: EventPayload) -> EventKind {
        EventKind {
            version: 1,
            run: RunId("r".into()),
            kind,
            at: Timestamp(0),
        }
    }

    /// A record reads back from the log once, by its Attempt, whatever else
    /// the log holds; a redelivered launch's second copy is not a second item.
    #[test]
    fn a_record_reads_back_once_by_its_attempt() {
        let record = StepWithheld {
            step: StepId("ship".into()),
            attempt: AttemptId("a1".into()),
            withheld: Withheld::new(
                WithheldKind::OidcToken,
                WithheldCause::Capped,
                "the token lives at most 3600 s",
            ),
        };
        let events = vec![
            entry(EventPayload::Raw(serde_json::json!({ "note": "n" }))),
            entry(record.payload()),
            entry(record.payload()),
        ];
        let log = WithheldLog::from_events(&events);
        assert!(log.holds(&record));
        assert_eq!(log.of_attempt(&record.step, &record.attempt).len(), 1);
        assert!(log
            .of_attempt(&record.step, &AttemptId("a2".into()))
            .is_empty());
    }

    /// The record is a Raw entry because the events table is decoded
    /// strictly: a tag this binary does not know fails the decode, so an
    /// older server could not read a Run that carried a new variant. A Raw
    /// entry with an `event` it does not know decodes as before.
    #[test]
    fn an_unknown_variant_fails_the_decode_and_a_raw_entry_does_not() {
        let unknown = serde_json::json!({ "StepWithheld": { "step": "s" } });
        assert!(serde_json::from_value::<EventPayload>(unknown).is_err());
        let raw = serde_json::json!({ "Raw": { "event": "SomethingLater", "step": "s" } });
        assert!(matches!(
            serde_json::from_value::<EventPayload>(raw),
            Ok(EventPayload::Raw(_))
        ));
    }

    /// A reason longer than the cap is cut on a character boundary.
    #[test]
    fn a_long_reason_is_cut_on_a_char_boundary() {
        let w = Withheld::new(
            WithheldKind::Secrets,
            WithheldCause::NotSet,
            "é".repeat(REASON_MAX_BYTES),
        );
        assert!(w.reason.len() <= REASON_MAX_BYTES);
        assert!(w.reason.chars().all(|c| c == 'é'));
    }
}
