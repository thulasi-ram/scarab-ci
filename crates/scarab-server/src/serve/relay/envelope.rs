//! What leaves Scarab, and in what form: one CloudEvents 1.0 event for each
//! row that is sent.
//!
//! Everything in an event is named here, field by field. A row is never passed
//! on, so a field added to a log later stays inside until someone adds it here.
//! Then every string goes through [`Limits`], whatever it is: no email address
//! leaves, and no text is longer than a receiver can expect.

use std::collections::HashMap;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use scarab_db_postgres::event_log::{EventLog, LogPoint, LogRecord, LogRow, RunEntries, RunLabel};
use scarab_engine::{
    DelegationTrail, EventPayload, RunStatus, StepCredentials, StepId, STEP_CREDENTIALS,
};
use scarab_identity::{security_event_kind as kind, SecurityEvent, SignInKind, SignInRecord};

/// The entries of the Run log that can be sent. The database picks them, so
/// the rest of a large log is not read; [`run_entry`] then decides.
pub(super) const RUN_ENTRIES: RunEntries = RunEntries {
    variants: &[
        "RunCreated",
        "RunTransitioned",
        "GateApproved",
        "GateResolved",
        "RunCancelRequested",
        "RunRerunRequested",
        // What `RunRerunRequested` was called, in older rows.
        "RunRestartRequested",
        "StepRetryRequested",
    ],
    raw: &[STEP_CREDENTIALS],
};

/// What a stand-in keeps of an event's data, beside the person's id: what the
/// server made, and an org's name. No Step, target, branch, Project or handle,
/// which people name.
const STAND_IN_FIELDS: &[&str] = &[
    "org",
    "run",
    "run_number",
    "op",
    "status",
    "passed",
    "count",
];

/// The type of the event that only asks whether the receiver works.
const CHECK: &str = "scarab.relay.check";

/// One event, ready to sign.
pub(super) struct Event {
    /// The same for a row on every try, from every replica and in a replay.
    pub id: String,
    pub kind: String,
    pub body: String,
}

/// What a row says, before its Run and its person are looked up.
pub(super) struct Draft {
    row: LogPoint,
    log: EventLog,
    kind: String,
    /// A person as the row names them: an id, or a handle in older rows.
    pub person: Option<String>,
    /// Who ended that person's session, as `person` is named.
    pub ended_by: Option<String>,
    pub about: About,
    data: Map<String, Value>,
}

impl Draft {
    /// The people its data names, by field: each is `null` there until it is
    /// looked up.
    fn people(&self) -> [(&'static str, Option<&str>); 2] {
        [
            ("person", self.person.as_deref()),
            ("ended_by", self.ended_by.as_deref()),
        ]
    }
}

pub(super) enum About {
    /// A Run, by id. `source`: with its Pipeline, branch and commit.
    Run { id: String, source: bool },
    /// What the row itself says it is about.
    Named(Option<String>),
}

/// What is done with a row.
pub(super) enum Choice {
    Send(Draft),
    /// Not a kind that is sent.
    Leave,
    /// A kind this build does not know, by name. A newer server wrote it.
    Unknown(String),
}

/// A Principal, as the lookup found it.
pub(super) struct Known {
    pub id: String,
    pub handle: String,
}

/// What the drafts of one read were looked up to.
#[derive(Default)]
pub(super) struct Names {
    pub runs: HashMap<String, RunLabel>,
    /// By id and by handle.
    pub people: HashMap<String, Known>,
}

/// Makes the events of one install.
pub(super) struct Envelope {
    source: String,
    /// Tells two installs apart that send to one receiver.
    install: String,
}

impl Envelope {
    pub fn new(public_url: &str) -> Self {
        let digest = Sha256::digest(public_url.as_bytes());
        Self {
            source: public_url.to_string(),
            install: digest.iter().take(4).map(|b| format!("{b:02x}")).collect(),
        }
    }

    /// The event that asks whether the receiver works. It says nothing.
    pub fn check(&self, now: i64) -> Event {
        let id = format!("{}-check-{now}", self.install);
        self.event(id, CHECK, now, None, Map::new())
    }

    pub fn finish(&self, draft: &Draft, names: &Names) -> Event {
        let (subject, data) = contents(draft, names);
        self.event(self.id(draft), &draft.kind, draft.row.at, subject, data)
    }

    /// The event without any text that a person chose, for a receiver that
    /// refuses the whole one: the same id, type and time.
    pub fn stand_in(&self, draft: &Draft, names: &Names, status: Option<u16>) -> Event {
        let (_, mut whole) = contents(draft, names);
        let mut data = Map::new();
        for field in STAND_IN_FIELDS {
            if let Some(value) = whole.remove(*field) {
                data.insert(field.to_string(), value);
            }
        }
        for (field, reference) in draft.people() {
            if whole.contains_key(field) {
                // Not the reference as the row has it: that can be a handle.
                let known = reference.and_then(|p| names.people.get(p));
                let person = known.map(|known| json!({ "id": known.id }));
                data.insert(field.into(), json!(person));
            }
        }
        data.insert("content_refused".into(), true.into());
        data.insert("refused_status".into(), json!(status));
        self.event(self.id(draft), &draft.kind, draft.row.at, None, data)
    }

    fn id(&self, draft: &Draft) -> String {
        let LogPoint { seq, at } = draft.row;
        // No `.`: the signature is over `<id>.<timestamp>.<body>`. The time is
        // in it because a restore from a backup hands numbers out again.
        format!("{}-{}-{seq}-{at}", self.install, draft.log.name())
    }

    fn event(
        &self,
        id: String,
        kind: &str,
        at: i64,
        subject: Option<String>,
        data: Map<String, Value>,
    ) -> Event {
        let mut limits = Limits::default();
        let mut data = limits.apply(Value::Object(data));
        let subject = subject.map(|s| limits.text(&s));
        if limits.cut {
            data["cut"] = true.into();
        }
        let time = chrono::DateTime::from_timestamp_millis(at)
            .unwrap_or_default()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut body = json!({
            "specversion": "1.0",
            "id": id,
            "source": self.source,
            "type": kind,
            "time": time,
            "datacontenttype": "application/json",
            "data": data,
        });
        if let Some(subject) = subject {
            body["subject"] = subject.into();
        }
        Event {
            id,
            kind: kind.to_string(),
            body: body.to_string(),
        }
    }
}

/// The subject and the data of the whole event.
fn contents(draft: &Draft, names: &Names) -> (Option<String>, Map<String, Value>) {
    let mut data = Map::new();
    let subject = match &draft.about {
        About::Named(name) => name.clone(),
        About::Run { id, source } => {
            let unknown = RunLabel::default();
            let run = names.runs.get(id).unwrap_or(&unknown);
            data.insert("org".into(), json!(run.org));
            data.insert("project".into(), json!(run.project));
            data.insert("run".into(), json!(id));
            data.insert("run_number".into(), json!(run.number));
            if *source {
                data.insert("pipeline".into(), json!(run.pipeline));
                data.insert("git_ref".into(), json!(run.git_ref));
                data.insert("sha".into(), json!(run.sha));
            }
            Some(match (&run.org, &run.project) {
                (Some(org), Some(project)) => format!("{org}/{project}/runs/{id}"),
                _ => format!("runs/{id}"),
            })
        }
    };
    data.extend(draft.data.clone());
    for (field, reference) in draft.people() {
        if data.contains_key(field) {
            data.insert(field.into(), person(reference, names));
        }
    }
    (subject, data)
}

/// A person as an event names them: the id, and the handle people read unless
/// it is an email address. `null` when all there is to say is an address.
fn person(reference: Option<&str>, names: &Names) -> Value {
    let Some(reference) = reference else {
        return Value::Null;
    };
    match names.people.get(reference) {
        Some(known) if known.handle.contains('@') => json!({ "id": known.id }),
        Some(known) => json!({ "id": known.id, "handle": known.handle }),
        None if reference.contains('@') => Value::Null,
        None => json!({ "id": reference }),
    }
}

/// What holds for every string that leaves.
#[derive(Default)]
struct Limits {
    /// Something was longer.
    cut: bool,
}

const LONGEST_TEXT: usize = 256;
const LONGEST_LIST: usize = 100;

impl Limits {
    fn apply(&mut self, value: Value) -> Value {
        match value {
            Value::String(text) => self.text(&text).into(),
            Value::Array(mut items) => {
                self.cut |= items.len() > LONGEST_LIST;
                items.truncate(LONGEST_LIST);
                items.into_iter().map(|v| self.apply(v)).collect()
            }
            Value::Object(fields) => {
                let fields = fields.into_iter().map(|(k, v)| (k, self.apply(v)));
                Value::Object(fields.collect())
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => value,
        }
    }

    /// `text` with each `/` part that holds an email address left out, and
    /// what is over the length.
    fn text(&mut self, text: &str) -> String {
        let shown = |part: &str| {
            if holds_address(part) {
                "<address>".to_string()
            } else {
                part.to_string()
            }
        };
        let text: Vec<String> = text.split('/').map(shown).collect();
        let text = text.join("/");
        self.cut |= text.chars().nth(LONGEST_TEXT).is_some();
        text.chars().take(LONGEST_TEXT).collect()
    }
}

/// Does `part` have something on both sides of an `@`? A domain needs no dot
/// (`sam@corp`). A library's source pinned to a commit is no address.
fn holds_address(part: &str) -> bool {
    let Some((name, after)) = part.rsplit_once('@') else {
        return false;
    };
    let commit = matches!(after.len(), 40 | 64) && after.chars().all(|c| c.is_ascii_hexdigit());
    // Whatever is before a commit must hold none of its own.
    let elsewhere = commit && holds_address(name);
    !name.is_empty() && !after.is_empty() && (!commit || elsewhere)
}

/// Decide what a row becomes.
pub(super) fn choose(log: EventLog, row: LogRow) -> Choice {
    let chosen = match row.record {
        LogRecord::Run { payload: None, .. } => return Choice::Leave,
        LogRecord::Run {
            run,
            payload: Some(payload),
        } => {
            let name = stored_name(&payload);
            let Ok(payload) = serde_json::from_value::<EventPayload>(payload) else {
                return Choice::Unknown(name);
            };
            let raw = matches!(payload, EventPayload::Raw(_));
            match run_entry(run, payload) {
                // Only the `Raw` entries that are sent are read.
                None if raw => return Choice::Unknown(name),
                chosen => chosen,
            }
        }
        LogRecord::Security(event) => match security_kind_is_sent(&event.kind) {
            None => return Choice::Unknown(event.kind),
            Some(false) => None,
            Some(true) => Some(security_event(*event)),
        },
        LogRecord::SignIn(record) => match SignInKind::parse(&record.kind) {
            None => return Choice::Unknown(record.kind),
            Some(kind) => Some(sign_in(kind, record)),
        },
    };
    let Some(Sent {
        kind,
        about,
        person,
        ended_by,
        data,
    }) = chosen
    else {
        return Choice::Leave;
    };
    let Value::Object(data) = data else {
        return Choice::Leave;
    };
    Choice::Send(Draft {
        row: row.point,
        log,
        kind,
        person,
        ended_by,
        about,
        data,
    })
}

/// What a kind that is sent says. `data` with a `person` or an `ended_by` gets
/// the one looked up.
struct Sent {
    kind: String,
    about: About,
    person: Option<String>,
    ended_by: Option<String>,
    data: Value,
}

/// The name a Run entry is stored under.
fn stored_name(payload: &Value) -> String {
    let name = match payload {
        Value::String(name) => Some(name),
        Value::Object(fields) if fields.contains_key("Raw") => {
            return payload["Raw"]["event"].as_str().unwrap_or("Raw").into();
        }
        Value::Object(fields) => fields.keys().next(),
        _ => None,
    };
    name.cloned().unwrap_or_default()
}

/// What a person did to a Run, how it started and ended, and which credentials
/// a Step was given. Not the scheduler's own steps in between.
fn run_entry(run: String, payload: EventPayload) -> Option<Sent> {
    let about = |source| About::Run {
        id: run.clone(),
        source,
    };
    let by_someone =
        |kind: &str, by: Option<String>, via: Option<DelegationTrail>, mut data: Value| {
            data["person"] = Value::Null;
            data["token"] = json!(via.map(|v| v.token_id));
            Some(Sent {
                kind: kind.to_string(),
                about: about(false),
                person: by,
                ended_by: None,
                data,
            })
        };
    let of_step = |StepId(step): StepId| json!({ "step": step });
    // No `_` arm: a new entry does not compile until someone decides.
    match payload {
        EventPayload::RunCreated => Some(Sent {
            kind: "scarab.run.created".into(),
            about: about(true),
            person: None,
            ended_by: None,
            data: json!({}),
        }),
        EventPayload::RunTransitioned { to, .. } => {
            let status = match to {
                RunStatus::Succeeded => "succeeded",
                RunStatus::Failed => "failed",
                RunStatus::Cancelled => "cancelled",
                RunStatus::DeadLettered => "dead_lettered",
                RunStatus::Pending | RunStatus::Running | RunStatus::Suspended => return None,
            };
            Some(Sent {
                kind: "scarab.run.finished".into(),
                about: about(true),
                person: None,
                ended_by: None,
                data: json!({ "status": status }),
            })
        }
        EventPayload::GateApproved { step, by, via } => {
            by_someone("scarab.gate.approved", Some(by), via, of_step(step))
        }
        // Not its reason, which a person or a Plugin wrote, and not the values
        // its condition read.
        EventPayload::GateResolved {
            step,
            passed,
            by,
            via,
            ..
        } => {
            let mut data = of_step(step);
            data["passed"] = passed.into();
            by_someone("scarab.gate.resolved", by, via, data)
        }
        EventPayload::RunCancelRequested { by, via } => {
            by_someone("scarab.run.cancel_requested", by, via, json!({}))
        }
        EventPayload::RunRerunRequested {
            target, by, via, ..
        } => by_someone("scarab.run.rerun_requested", by, via, of_step(target)),
        EventPayload::StepRetryRequested {
            target, by, via, ..
        } => by_someone("scarab.step.retry_requested", by, via, of_step(target)),
        EventPayload::Raw(_) => {
            StepCredentials::from_payload(&payload).map(|given| credentials_given(about, given))
        }
        EventPayload::StepTransitioned { .. }
        | EventPayload::AttemptStarted { .. }
        | EventPayload::AttemptFinished { .. }
        | EventPayload::GateReleased { .. }
        | EventPayload::EnvironmentApprovalMet { .. }
        | EventPayload::StepSkipped { .. }
        // Its reason is free text; the Run's last status says it.
        | EventPayload::RunDeadLettered { .. }
        | EventPayload::RunCreationFailed { .. }
        | EventPayload::GateExpired { .. }
        | EventPayload::AttemptReadopted { .. }
        | EventPayload::AttemptSuperseded { .. }
        | EventPayload::RunBudgetExhausted { .. }
        | EventPayload::StepServicesUnready { .. }
        | EventPayload::RunSnapshotsPinned { .. }
        | EventPayload::RunSnapshotsUnpinned { .. }
        | EventPayload::WorkspaceInputCollisions { .. }
        | EventPayload::StepInfraCondition { .. } => None,
    }
}

/// The names of what a Step was given, never a value.
fn credentials_given(about: impl Fn(bool) -> About, given: StepCredentials) -> Sent {
    let identities: Vec<Value> = given
        .cloud_identities
        .iter()
        .map(|i| {
            json!({
                "name": i.name, "id": i.id, "target": i.target,
                "usable_before_approval": i.usable_before_approval,
            })
        })
        .collect();
    let forge_token = given
        .forge_token
        .map(|t| json!({ "repository": t.repository, "access": t.access, "minted": t.minted }));
    let registry = given
        .registry_credential
        .map(|r| json!({ "source": r.source }));
    Sent {
        kind: "scarab.step.credentials_given".into(),
        about: about(false),
        person: None,
        ended_by: None,
        data: json!({
            "step": given.step,
            "attempt": given.attempt,
            "secrets": given.secrets,
            "cloud_identities": identities,
            "forge_token": forge_token,
            "registry_credential": registry,
        }),
    }
}

/// Whether a kind of the audit log is sent; `None` for one nobody decided on.
/// Left inside are the steps before a change, and a note about a passkey that
/// nobody has to act on.
fn security_kind_is_sent(name: &str) -> Option<bool> {
    match name {
        kind::OP_AUTHORISED
        | kind::STEP_UP_CONFIRMED
        | kind::REQUEST_RAISED
        | kind::REQUEST_CONFIRMED
        | kind::REQUEST_EXECUTED
        | kind::REQUEST_FAILED
        | kind::PASSKEY_COUNTER_REGRESSED => Some(false),
        kind::STEP_UP_REFUSED
        | kind::OP_COMPLETED
        | kind::PASSKEY_ENROLLED
        | kind::PASSKEY_REMOVED
        | kind::PASSKEY_RESET
        | kind::PASSKEY_BREAK_GLASS_RESET
        | kind::PASSKEY_CLONE_SUSPECTED
        | kind::PASSKEY_MOVED_ON_MERGE
        | kind::PASSKEY_REMOVED_ON_MERGE
        | kind::GUARD_NOT_CONSULTED
        | kind::BINDING_OPERATOR_GRANT
        | kind::SECRET_MATCH_CHECKED
        | kind::SECRET_MATCH_LIMITS_CHANGED
        | kind::FORK_RUN_APPROVAL_CHANGED
        | kind::OAUTH_LOOPBACK_REDIRECTS_CHANGED
        | kind::LEFT_ORG_BINDING_REMOVED
        | kind::LEFT_ORG_APPROVER_REMOVED
        | kind::LEFT_ORG_APPROVER_KEPT
        | kind::LEFT_ORG_TOKEN_REVOKED
        | kind::LEFT_ORG_ACCESS_REMOVED
        | kind::FORGE_ROLE_ENDED
        | kind::FORGE_ROLE_KEPT
        | kind::PERSON_REMOVED
        | kind::PERSON_RESTORED
        | kind::RUN_FILES_DELETION_REQUESTED
        | kind::RUN_FILES_DELETION_FINISHED
        | kind::ACCESS_OPERATOR_ENDED
        | kind::ACCESS_REVIEW_READ
        | kind::REPOSITORY_DIFFERENCES_READ
        | kind::LEFT_ORG_GROUP_MEMBER_REMOVED
        | kind::LEFT_ORG_ENVIRONMENT_MAINTAINER_REMOVED
        | kind::MEMBER_GROUP_CREATED
        | kind::MEMBER_GROUP_RENAMED
        | kind::MEMBER_GROUP_DELETED
        | kind::MEMBER_GROUP_MEMBER_ADDED
        | kind::MEMBER_GROUP_MEMBER_REMOVED
        | kind::ENVIRONMENT_MAINTAINER_GRANTED
        | kind::ENVIRONMENT_MAINTAINER_MOVED
        | kind::ENVIRONMENT_MAINTAINER_REVOKED
        | kind::ENVIRONMENT_MAINTAINER_RULES_CHANGED
        | kind::FORGE_GROUP_ADDED
        | kind::FORGE_GROUP_MEMBERS_CHANGED
        | kind::REPAIR_APPLIED
        | kind::REPAIR_REFUSED
        | kind::MOVE_REQUESTED
        | kind::PLUGIN_ADDRESS_SET
        | kind::PLUGIN_ADDRESS_STOPPED
        | kind::CHART_ITEM_APPLIED
        | kind::CHART_ITEM_TAKEN_OVER
        | kind::CHART_ITEM_RELEASED
        | kind::CHART_APPROVER_CONFIRMED => Some(true),
        _ => None,
    }
}

/// The same fields for every kind. Of the detail, which holds what people
/// typed and differs from kind to kind, only the HTTP status.
fn security_event(event: SecurityEvent) -> Sent {
    // A passkey's target is the label its owner typed.
    let labelled = [Some(&event.kind), event.op.as_ref()]
        .into_iter()
        .flatten()
        .any(|name| name.starts_with("passkey."));
    let target = event.target.filter(|_| !labelled);
    Sent {
        kind: format!("scarab.security.{}", event.kind),
        about: About::Named(target.clone()),
        person: Some(event.subject),
        ended_by: None,
        data: json!({
            "org": event.org,
            "op": event.op,
            "target": target,
            "person": null,
            "caller": event.caller,
            "status": event.detail.get("status").and_then(Value::as_u64),
        }),
    }
}

/// Without the session's hash, which ties the rows of one session together and
/// is of use only beside the other logs. Without the client's address, which
/// Scarab could not delete from where it is sent.
fn sign_in(kind: SignInKind, record: SignInRecord) -> Sent {
    let mut data = json!({
        "person": null,
        "provider": record.provider,
        "login_kind": record.login_kind,
        "reason": record.reason,
        "count": record.count,
    });
    if kind == SignInKind::Ended {
        data["ended_by"] = Value::Null;
    }
    Sent {
        kind: format!("scarab.sign_in.{}", kind.as_str()),
        about: About::Named(None),
        person: record.principal_id,
        ended_by: record.ended_by,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use scarab_identity::LoginKind;

    const RUN: &str = "8d1f6c1e-52b7-4c56-9a0e-3f3d1f0a7c11";
    const AT: i64 = 1_798_535_643_120;
    /// `printf https://ci.acme.example | shasum -a 256 | cut -c1-8`
    const INSTALL: &str = "97ae0743";

    fn names() -> Names {
        let known = |id: &str, handle: &str| Known {
            id: id.into(),
            handle: handle.into(),
        };
        Names {
            runs: HashMap::from([(
                RUN.to_string(),
                RunLabel {
                    org: Some("acme".into()),
                    project: Some("web".into()),
                    number: Some(1841),
                    pipeline: Some(".scarab/release.yaml".into()),
                    git_ref: Some("refs/heads/main".into()),
                    sha: Some("5b4745ce9".into()),
                },
            )]),
            people: HashMap::from([
                ("p_4be0c2".to_string(), known("p_4be0c2", "github:alice")),
                (
                    "p_77aa01".to_string(),
                    known("p_77aa01", "sam@acme.example"),
                ),
            ]),
        }
    }

    /// The bodies of what `record` becomes, whole and as the stand-in;
    /// `None` when it is not sent.
    fn both(log: EventLog, record: LogRecord) -> Option<[Value; 2]> {
        let point = LogPoint {
            seq: 481_223,
            at: AT,
        };
        let Choice::Send(draft) = choose(log, LogRow { point, record }) else {
            return None;
        };
        let envelope = Envelope::new("https://ci.acme.example");
        let events = [
            envelope.finish(&draft, &names()),
            envelope.stand_in(&draft, &names(), Some(403)),
        ];
        Some(events.map(|event| {
            assert!(!event.id.contains('.'), "{}", event.id);
            let body: Value = serde_json::from_str(&event.body).unwrap();
            assert_eq!(body["id"], event.id);
            body
        }))
    }

    fn sent(log: EventLog, record: LogRecord) -> Option<Value> {
        both(log, record).map(|[whole, _]| whole)
    }

    fn run_entry(payload: Value) -> Option<Value> {
        let record = LogRecord::Run {
            run: RUN.into(),
            payload: Some(payload),
        };
        sent(EventLog::Runs, record)
    }

    /// A row with something in every column.
    fn audit_row(kind: &str, op: &str, target: &str, subject: &str) -> LogRecord {
        LogRecord::Security(Box::new(SecurityEvent {
            seq: 1,
            id: "e-1".into(),
            org: Some("acme".into()),
            at: AT,
            kind: kind.into(),
            subject: subject.into(),
            caller: "session:cookie".into(),
            op: Some(op.into()),
            target: Some(target.into()),
            confirmation_id: Some("c-1".into()),
            request_id: Some("r-1".into()),
            passkey_id: Some("k-1".into()),
            session_hash: Some("5e55104".into()),
            detail: json!({ "status": 200, "name": "typed by someone" }),
        }))
    }

    fn security(kind: &str, target: &str, subject: &str) -> Option<Value> {
        let row = audit_row(kind, "token.revoke", target, subject);
        sent(EventLog::Security, row)
    }

    /// Each event as a receiver gets it, whole: a field that is added, renamed
    /// or lost shows here. The rows hold more than the events do (a reason, a
    /// condition's values, a session's hash, a detail).
    #[test]
    fn an_event_holds_these_fields_and_no_others() {
        let envelope = |log: &str, kind: &str, subject: Value, data: Value| {
            let mut event = json!({
                "specversion": "1.0",
                "id": format!("{INSTALL}-{log}-481223-1798535643120"),
                "source": "https://ci.acme.example",
                "type": kind,
                "time": "2026-12-29T09:14:03.120Z",
                "datacontenttype": "application/json",
                "data": data,
            });
            if !subject.is_null() {
                event["subject"] = subject;
            }
            event
        };
        let of_run = |kind: &str, more: Value| {
            let mut data = json!({
                "org": "acme", "project": "web", "run": RUN, "run_number": 1841
            });
            for (name, value) in more.as_object().unwrap() {
                data[name] = value.clone();
            }
            envelope("run", kind, format!("acme/web/runs/{RUN}").into(), data)
        };
        let alice = json!({ "id": "p_4be0c2", "handle": "github:alice" });

        let approved = json!({ "GateApproved": {
            "step": "release-prod", "by": "p_4be0c2",
            "via": { "token_id": "tok_71c9", "token_kind": "issued" } } });
        assert_eq!(
            run_entry(approved).unwrap(),
            of_run(
                "scarab.gate.approved",
                json!({ "step": "release-prod", "person": alice, "token": "tok_71c9" })
            )
        );
        let resolved = json!({ "GateResolved": {
            "step": "release-prod", "attempt": "a1", "passed": false, "reason": "too late today",
            "condition": { "expression": "x", "values": { "x": "private" } } } });
        assert_eq!(
            run_entry(resolved).unwrap(),
            of_run(
                "scarab.gate.resolved",
                json!({ "step": "release-prod", "passed": false, "person": null, "token": null })
            )
        );
        assert_eq!(
            run_entry(json!({ "RunTransitioned": { "from": "Running", "to": "Succeeded" } }))
                .unwrap(),
            of_run(
                "scarab.run.finished",
                json!({
                    "pipeline": ".scarab/release.yaml", "git_ref": "refs/heads/main",
                    "sha": "5b4745ce9", "status": "succeeded"
                })
            )
        );
        let given = json!({ "Raw": {
            "event": "StepCredentials", "v": 1, "step": "push-image", "attempt": "a1",
            "secrets": ["SENTRY_DSN"], "later_field": "stays inside",
            "cloud_identities": [{ "name": "prod-push", "id": "ci-1", "target": "eu-registry" }],
            "forge_token": { "repository": "acme/web", "access": "read", "minted": true } } });
        assert_eq!(
            run_entry(given).unwrap(),
            of_run(
                "scarab.step.credentials_given",
                json!({
                    "step": "push-image", "attempt": "a1", "secrets": ["SENTRY_DSN"],
                    "cloud_identities":
                        [{ "name": "prod-push", "id": "ci-1", "target": "eu-registry",
                           "usable_before_approval": false }],
                    "forge_token": { "repository": "acme/web", "access": "read", "minted": true },
                    "registry_credential": null
                })
            )
        );
        assert_eq!(
            security("op.completed", "acme/tok_71c9", "p_4be0c2").unwrap(),
            envelope(
                "security",
                "scarab.security.op.completed",
                json!("acme/tok_71c9"),
                json!({
                    "org": "acme", "op": "token.revoke", "target": "acme/tok_71c9",
                    "person": alice, "caller": "session:cookie", "status": 200
                })
            )
        );
        let signed_in = LogRecord::SignIn(SignInRecord {
            seq: 1,
            at: AT,
            kind: "signed_in".into(),
            principal_id: Some("p_77aa01".into()),
            provider: Some("okta".into()),
            login_kind: Some("browser".into()),
            reason: None,
            count: 1,
            session_hash: Some("5e55104".into()),
            ended_by: None,
            client_address: Some("203.0.113.9".into()),
        });
        // This person's handle is an email address. Neither it nor the
        // client's address is sent.
        assert_eq!(
            sent(EventLog::SignIns, signed_in).unwrap(),
            envelope(
                "sign_in",
                "scarab.sign_in.signed_in",
                Value::Null,
                json!({
                    "person": { "id": "p_77aa01" }, "provider": "okta",
                    "login_kind": "browser", "reason": null, "count": 1
                })
            )
        );
        let ended = SignInRecord::ended("5e55104", "p_77aa01", LoginKind::Browser, "p_4be0c2", AT);
        let ended = sent(EventLog::SignIns, LogRecord::SignIn(ended)).unwrap();
        assert_eq!(ended["type"], "scarab.sign_in.ended");
        assert_eq!(
            ended["data"],
            json!({
                "person": { "id": "p_77aa01" }, "ended_by": alice, "provider": null,
                "login_kind": "browser", "reason": null, "count": 1
            })
        );
    }

    /// Kills: a text that a person chose in the stand-in for an event that was
    /// refused for such a text; a stand-in that cannot be told from the event,
    /// or that is not the same event by its id, type and time.
    #[test]
    fn a_stand_in_holds_no_name_that_a_person_chose() {
        let crafted = "<script>alert(1)</script>";
        let gate = json!({ "GateApproved": { "step": crafted, "by": "p_4be0c2" } });
        let gate = LogRecord::Run {
            run: RUN.into(),
            payload: Some(gate),
        };
        let mint = audit_row("op.completed", "token.mint_own", crafted, crafted);
        for (log, record, data) in [
            (
                EventLog::Runs,
                gate,
                json!({
                    "org": "acme", "run": RUN, "run_number": 1841, "person": { "id": "p_4be0c2" },
                    "content_refused": true, "refused_status": 403
                }),
            ),
            (
                EventLog::Security,
                mint,
                json!({
                    "org": "acme", "op": "token.mint_own", "status": 200, "person": null,
                    "content_refused": true, "refused_status": 403
                }),
            ),
        ] {
            let [mut whole, stand_in] = both(log, record).unwrap();
            assert!(whole.to_string().contains(crafted), "{whole}");
            whole.as_object_mut().unwrap().remove("subject");
            whole["data"] = data;
            assert_eq!(stand_in, whole);
        }
    }

    /// Kills: an email address in a target, a branch or a person's place; a
    /// passkey's label; a text or a list of any length; a library's pinned
    /// source taken for an address.
    #[test]
    fn no_address_leaves_and_every_text_and_list_ends() {
        let target = |target: &str| {
            let event = security("op.completed", target, "p_4be0c2").unwrap();
            assert_eq!(event["subject"], event["data"]["target"]);
            event["data"]["target"].clone()
        };
        assert_eq!(target("acme/sam@corp/web"), "acme/<address>/web");
        assert_eq!(target("acme/Sam <sam@acme.example>"), "acme/<address>");
        let pinned = format!("github.com/acme/libs//build.yaml@{}", "a1".repeat(20));
        assert_eq!(target(&pinned), pinned.as_str());

        let unknown = security("op.completed", "acme", "sam@acme.example").unwrap();
        assert_eq!(unknown["data"]["person"], Value::Null);
        for (kind, op) in [
            ("passkey.removed", "passkey.remove"),
            ("step_up.refused", "passkey.add"),
        ] {
            let row = audit_row(kind, op, "Sam's laptop", "p_4be0c2");
            let labelled = sent(EventLog::Security, row).unwrap();
            assert_eq!(labelled["data"]["target"], Value::Null);
            assert!(labelled.get("subject").is_none(), "{labelled}");
        }

        let secrets: Vec<String> = (0..101).map(|i| format!("S{i}")).collect();
        let long = "x".repeat(257);
        let cut = run_entry(json!({ "Raw": {
            "event": "StepCredentials", "step": long, "attempt": "a1", "secrets": secrets } }))
        .unwrap();
        let data = &cut["data"];
        assert_eq!(data["secrets"].as_array().unwrap().len(), 100);
        assert_eq!(data["step"].as_str().unwrap().len(), 256);
        assert_eq!(data["cut"], true);
    }

    /// Kills: a kind added to the audit log that nobody decided on, and an
    /// entry of the Run log that is chosen here and never read from the
    /// database, or the other way round.
    #[test]
    fn every_kind_is_decided_and_each_one_sent_is_read() {
        for name in kind::ALL {
            assert!(
                security_kind_is_sent(name).is_some(),
                "decide in security_kind_is_sent whether `{name}` leaves Scarab"
            );
        }
        assert_eq!(security_kind_is_sent("added.tomorrow"), None);
        let step = |name: &str| json!({ name: { "target": "s", "invalidated": [], "by": null } });
        let samples = [
            json!("RunCreated"),
            json!({ "RunTransitioned": { "from": "Running", "to": "DeadLettered" } }),
            json!({ "GateApproved": { "step": "s", "by": "p_4be0c2" } }),
            json!({ "GateResolved": { "step": "s", "attempt": "a1", "passed": true } }),
            json!({ "RunCancelRequested": { "by": null } }),
            step("RunRerunRequested"),
            step("RunRestartRequested"),
            step("StepRetryRequested"),
        ];
        let read: Vec<String> = samples.iter().map(stored_name).collect();
        assert_eq!(read, RUN_ENTRIES.variants);
        for sample in samples {
            assert!(run_entry(sample.clone()).is_some(), "{sample}");
        }
        for left in [
            json!({ "RunTransitioned": { "from": "Pending", "to": "Running" } }),
            json!({ "GateReleased": { "step": "s" } }),
            json!({ "Raw": { "event": "Other", "step": "s" } }),
        ] {
            assert!(run_entry(left.clone()).is_none(), "{left}");
        }
    }
}
