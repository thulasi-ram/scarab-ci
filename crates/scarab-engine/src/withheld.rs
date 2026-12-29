//! What an Attempt of a Step was launched with ([`StepCredentials`]), and what
//! it was given less of than its Pipeline declared (git-bug 869e9e3): secrets
//! it declares, a cloud identity it asks for, forge write access, a registry
//! credential, results or artifacts it wrote that were not collected,
//! `resources:` the operator's config replaced, BuildKit's process sandbox its
//! build library did not confirm. Scarab never does the second silently: the
//! launch logs a warning naming the Run and the Step, and the Run page shows the
//! reason on the Step and in a roll-up for the Run.
//!
//! A decision made from state read at that moment (the signing keys, an
//! approval, an org's trust in a library, a forge call, the secret store)
//! is recorded where it is made, as a [`StepWithheld`] on the Run's event log
//! ([`record`]: a launch decorator in the server, or the scheduler at settle).
//! A decision the stored Run already says (its deploy context, a Step's stored
//! spec) is derived when the Run is read, and not recorded.
//!
//! Either record is an [`EventPayload::Raw`] entry, `{event: "StepWithheld",
//! step, attempt, kind, cause, reason}` for one, not a variant of its own: the
//! events table is decoded strictly, so a server built before a new variant fails to read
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
    /// A cloud identity the Step asks for in `identities:` (ADR-0090).
    CloudIdentity,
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
    /// BuildKit's process sandbox, which the Step's Pod was made for.
    ProcessSandbox,
    /// The ServiceAccount the operator's placement gives every Step.
    ServiceAccount,
}

impl WithheldKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Secrets => "secrets",
            Self::CloudIdentity => "cloud_identity",
            Self::ForgeToken => "forge_token",
            Self::RegistryCredential => "registry_credential",
            Self::Results => "results",
            Self::Artifacts => "artifacts",
            Self::Resources => "resources",
            Self::ProcessSandbox => "process_sandbox",
            Self::ServiceAccount => "service_account",
        }
    }
}

/// Why a Step was given less.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithheldCause {
    /// The Run is treated as code from a fork: a fork's pull request, or a
    /// run started at a commit rather than a branch or tag.
    ForkCode,
    /// The Run names no Environment. Run creation now refuses a Step that
    /// declares secrets in such a Run (flow audit S2); a Run created before
    /// that refusal still launches one, without its secrets, and says so.
    NoEnvironment,
    /// No approval admits the Step yet (or the one that did went stale).
    BeforeApproval,
    /// The value is not set in any scope the Step reads.
    NotSet,
    /// What the Step gets is shorter or smaller than it asks for.
    Capped,
    /// The forge could not give it at this launch, or the results the Step
    /// wrote were not delivered (a Step that declares no `results:` does not
    /// fail for it).
    Unavailable,
    /// The org does not trust the Step's library with it: not when the Run
    /// was created, or no longer at this launch. (Run creation refuses the
    /// repository's own `registry_auth` Step, flow audit R2; a Run created
    /// before that refusal still launches one, without the credential, and
    /// says so with this cause.)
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
    /// What the Step was given is not confirmed: its build library did not
    /// say that BuildKit ran with the process sandbox its Pod was made for.
    NotConfirmed,
    /// This server is not set up to give it: it has no cloud identity
    /// signing keys.
    NotSetUp,
    /// The Run, which names no Environment, may not build the repository's
    /// own code: a comment started it, or it recorded no trigger or tenant.
    NotRepositoryCode,
    /// This server does not yet give a credential of this form: a
    /// `certificate` cloud identity, which needs a plugin to serve it.
    FormNotServed,
    /// The launch-time check no longer admits the Step: at a refresh, its
    /// cloud identity is not renewed for the rest of the Attempt.
    NoLongerAdmitted,
    /// At a refresh, the cloud identity's name resolves to another
    /// identity than the one the Step launched with (deleted and created
    /// again, or a more specific one of the name defined since): it is not
    /// renewed for the rest of the Attempt.
    Changed,
    /// The Environment the Run was created under was deleted and one of the
    /// name created since: its cloud identities are the new Environment's
    /// authority, which the Run was never admitted to.
    EnvironmentReplaced,
    /// The Step asks for a cloud identity, which it runs with instead.
    CloudIdentity,
    /// The org chose no cloud identity for the entry of the Step's library
    /// (ADR 0099).
    NotChosen,
    /// The org took back or changed the cloud identity it had chosen for the
    /// entry of the Step's library since the Run was created.
    PermissionRemoved,
    /// The cloud identity is limited to the Steps of a library, and this Step
    /// is not one of them.
    OtherLibrary,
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
            Self::NotConfirmed => "not_confirmed",
            Self::NotSetUp => "not_set_up",
            Self::NotRepositoryCode => "not_repository_code",
            Self::FormNotServed => "form_not_served",
            Self::NoLongerAdmitted => "no_longer_admitted",
            Self::Changed => "changed",
            Self::EnvironmentReplaced => "environment_replaced",
            Self::CloudIdentity => "cloud_identity",
            Self::NotChosen => "not_chosen",
            Self::PermissionRemoved => "permission_removed",
            Self::OtherLibrary => "other_library",
        }
    }

    /// A cause that can differ from one Attempt to the next (a forge call
    /// that failed, a secret set since, a trust revoked since). Any other is
    /// the same decision at every Attempt.
    pub fn varies_by_attempt(self) -> bool {
        matches!(
            self,
            Self::Unavailable
                | Self::NotTrusted
                | Self::NotSet
                | Self::NotSetUp
                | Self::NoLongerAdmitted
                | Self::Changed
                | Self::PermissionRemoved
                | Self::OtherLibrary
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
/// record and shows it as it is, and so does one that no longer gives what
/// a record names (`oidc_token`, the per-step token 0.17 and earlier
/// minted).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Withheld {
    pub kind: String,
    pub cause: String,
    /// Names only from the Pipeline file (secret names, step ids, the
    /// Environment's name) and fixed wording: never a host, a token, a
    /// library's source or a store's error. A library's reason for an entry of
    /// its `permissions:` is quoted too. One name is the operator's: the
    /// ServiceAccount a Step with cloud identities does not get
    /// ([`WithheldKind::ServiceAccount`]).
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
            NotConfirmed,
            NotSetUp,
            NotRepositoryCode,
            FormNotServed,
            NoLongerAdmitted,
            Changed,
            CloudIdentity,
            NotChosen,
            PermissionRemoved,
            OtherLibrary,
        ]
        .into_iter()
        .find(|c| c.as_str() == self.cause)
    }
}

/// The permissions of a Step from a library with a `permissions:` list, as
/// Run creation decided them (ADR 0099).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryStep {
    /// The entries of the library's `cloud_identities` the Step has an
    /// identity for. Each launch and refresh checks that the org's choice is
    /// still that identity.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identities: Vec<LibraryIdentity>,
    /// Of the secrets the Step declares, those its library lists as
    /// optional: one no longer set when the Step launches is left out,
    /// where another fails the launch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_secrets: Vec<String>,
    /// What the Step runs without for the whole Run, each with why: an
    /// optional entry that was missing, or what a fork's Run is not given.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld: Vec<Withheld>,
}

impl LibraryStep {
    pub fn is_empty(&self) -> bool {
        self.identities.is_empty() && self.optional_secrets.is_empty() && self.withheld.is_empty()
    }
}

/// One entry of a library's `cloud_identities` a Step has an identity for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryIdentity {
    /// The org that chose it.
    pub org: String,
    /// The library's source, without its commit: what the choice is kept
    /// against.
    pub source: String,
    /// The content hash of the library version the Step is from, whose
    /// repository the choice must be for. Empty in a spec stored before
    /// 0.27.0, whose choice is looked up by the source alone and which no
    /// identity limited to a library lets have it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// The entry's name in the library.
    pub request: String,
    /// The identity the org had chosen when the Run was created.
    pub identity: String,
    /// The Step runs without it when the choice is taken back; a required
    /// one refuses the launch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

/// The most file names of each kind a [`SkippedResults`] keeps; the rest
/// are counted in [`SkippedResults::more`].
pub const SKIPPED_MAX_FILES: usize = 64;

/// The files under `/scarab/results` a backend did not read as results
/// (git-bug 869e9e3, RS1): the k8s results sidecar lists them to the ingest,
/// the local executor returns them from
/// [`Executor::results_skipped`](crate::ports::Executor::results_skipped).
/// As JSON it is the sidecar's `x-scarab-results-skipped` header.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedResults {
    /// Not named `<name>.json`: a dotfile, a sub-directory (`<dir>/`), any
    /// other name.
    #[serde(default)]
    pub misnamed: Vec<String>,
    /// Named `<name>.json`, and not valid JSON or not readable.
    #[serde(default)]
    pub invalid: Vec<String>,
    /// Names left out of a capped list, counted only.
    #[serde(default)]
    pub more: usize,
}

impl SkippedResults {
    pub fn is_empty(&self) -> bool {
        self.misnamed.is_empty() && self.invalid.is_empty() && self.more == 0
    }

    /// The same list with at most [`SKIPPED_MAX_FILES`] names of each kind,
    /// the rest counted in `more`.
    pub fn capped(mut self) -> Self {
        for list in [&mut self.misnamed, &mut self.invalid] {
            if list.len() > SKIPPED_MAX_FILES {
                self.more = self.more.saturating_add(list.len() - SKIPPED_MAX_FILES);
                list.truncate(SKIPPED_MAX_FILES);
            }
        }
        self
    }

    /// What the Run page says of these files, for a Step that declares
    /// `declared` in `results:`. A file's name is the Step's to choose, so a
    /// reason quotes only the result names the Pipeline declares (a file
    /// whose name, without a leading dot, a trailing `/` or its extension,
    /// is one), and counts the rest.
    pub fn withheld(&self, declared: &[String]) -> Option<Withheld> {
        let stem = |f: &str| {
            let f = f.trim_start_matches('.').trim_end_matches('/');
            f.split('.').next().unwrap_or(f).to_string()
        };
        let mut parts: Vec<String> = Vec::new();
        let mut others = self.more;
        let mut misnamed_declared: Vec<&str> = Vec::new();
        for f in &self.misnamed {
            match declared.iter().find(|d| **d == stem(f)) {
                Some(d) if !misnamed_declared.contains(&d.as_str()) => {
                    misnamed_declared.push(d.as_str())
                }
                Some(_) => {}
                None => others += 1,
            }
        }
        let mut invalid_declared: Vec<&str> = Vec::new();
        for f in &self.invalid {
            match declared.iter().find(|d| f.as_str() == format!("{d}.json")) {
                Some(d) => invalid_declared.push(d.as_str()),
                None => others += 1,
            }
        }
        for d in misnamed_declared {
            parts.push(format!(
                "result `{d}` was written to a file not named `{d}.json`"
            ));
        }
        for d in invalid_declared {
            parts.push(format!("`{d}.json` does not hold valid JSON"));
        }
        match others {
            0 => {}
            1 => parts.push("1 other file is not a `<name>.json` file of valid JSON".to_string()),
            n => parts.push(format!(
                "{n} other files are not `<name>.json` files of valid JSON"
            )),
        }
        if parts.is_empty() {
            return None;
        }
        Some(Withheld::new(
            WithheldKind::Results,
            WithheldCause::Skipped,
            format!(
                "{}, so not read: a result is read only from /scarab/results/<name>.json holding \
                 valid JSON",
                parts.join("; ")
            ),
        ))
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

/// The `event` of the [`EventPayload::Raw`] entry a [`StepCredentials`] is.
pub const STEP_CREDENTIALS: &str = "StepCredentials";

/// The credentials an Attempt of a Step was launched with, by name: an audit
/// record on the Run's event log, which everyone who can view the Run reads.
/// A launch spec makes one with
/// [`StepSpec::credentials_given`](crate::StepSpec::credentials_given).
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
    /// The identity is usable before approval (ADR 0107), and its credential
    /// says so whether or not an approval admitted the Step.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub usable_before_approval: bool,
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

    /// The record `payload` is, or `None` for any other entry.
    pub fn from_payload(payload: &EventPayload) -> Option<Self> {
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
                WithheldKind::Resources,
                WithheldCause::Capped,
                "the step's memory is capped at 4 GiB",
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
