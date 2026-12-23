//! What the chart's values do to a database. Nothing here reads or writes:
//! the caller passes what is stored and writes the outcome.

use std::collections::{HashMap, HashSet};
use std::fmt;

use scarab_forge::project_name_key;
use scarab_identity::NamedApproverEntry;
use scarab_policy::policy::Policy;
use scarab_policy::store::StoredPolicy;
use scarab_project::{EnvironmentProjectPrivilegeGrant, NewOrgEnvironmentName, OrgEnvironment};
use serde_json::Value;

use crate::approvers::{approver_list, KnownApprovers, RecordedApprover};
use crate::entry::{EnvironmentEntry, ItemKey, ItemKind, OrgSettings, PolicyEntry};
use crate::settings::{differing, environment_settings, shown, ENVIRONMENT_PARTS, POLICY_PARTS};

/// The most live Policies one Org, or one Project, may hold: the limit the
/// API holds a create to.
pub const MAX_POLICIES_PER_SCOPE: usize = 256;

/// An Environment as it is stored, with every Project's privilege grant.
#[derive(Debug, Clone)]
pub struct StoredEnvironment {
    pub environment: OrgEnvironment,
    pub grants: Vec<EnvironmentProjectPrivilegeGrant>,
}

/// That the chart owns an item, and what it last wrote.
#[derive(Debug, Clone)]
pub struct ItemRecord {
    pub key: ItemKey,
    /// The settings as last written, without the approvers.
    pub written: Value,
    /// An Environment's approvers; empty for a Policy.
    pub approvers: Vec<RecordedApprover>,
    /// When the chart last changed the item (unix ms).
    pub applied_at: i64,
}

/// The database's side.
#[derive(Debug, Clone, Default)]
pub struct ChartState {
    /// The Environments and live Policies of every Org the values or a
    /// record name.
    pub environments: Vec<StoredEnvironment>,
    pub policies: Vec<StoredPolicy>,
    pub records: Vec<ItemRecord>,
    pub approvers: KnownApprovers,
    /// Every Org of the install, and every Project as `(org, name)`.
    pub orgs: Vec<String>,
    pub projects: Vec<(String, String)>,
}

/// What happens to an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    /// The UI's until now.
    TakenOver,
    Changed,
    /// The item is as the values say; only the record is written.
    Recorded,
}

/// What an item becomes.
#[derive(Debug, Clone)]
pub enum Target {
    Environment {
        /// With the approver list to store. Its id and stamps are not set.
        environment: Box<OrgEnvironment>,
        grants: Vec<EnvironmentProjectPrivilegeGrant>,
        approvers: Vec<RecordedApprover>,
    },
    Policy {
        /// The Project as the values spell it.
        project: Option<String>,
        policy: Box<Policy>,
        /// The id and version of the one that is live; `None` creates it.
        stored: Option<(String, u64)>,
    },
}

/// One item the start writes.
#[derive(Debug, Clone)]
pub struct Change {
    pub key: ItemKey,
    pub kind: ChangeKind,
    pub target: Target,
    /// The settings before and after, an Environment's with `approvers`.
    pub old: Option<Value>,
    pub new: Value,
    /// The parts that someone changed since the chart last wrote them: a
    /// server of an older version let them (ADR-0101 §7).
    pub edited_outside: Vec<String>,
}

impl Change {
    /// The settings as the record keeps them: without the approvers.
    pub fn written(&self) -> Value {
        match self.key.kind {
            ItemKind::Environment => without_approvers(&self.new),
            ItemKind::Policy => self.new.clone(),
        }
    }
}

/// An item that refuses the start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub key: ItemKey,
    pub why: String,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.key, self.why)
    }
}

/// An item someone changed since the chart last wrote it, whose change the
/// start undoes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditedOutside {
    pub key: ItemKey,
    pub parts: Vec<String>,
    /// The entry says `take_over: true`, which accepts the loss.
    pub accepted: bool,
}

impl fmt::Display for EditedOutside {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} was changed since the chart last wrote it ({}).",
            self.key,
            self.parts.join(", ")
        )?;
        if self.accepted {
            f.write_str(" The chart's values replace the change.")
        } else {
            f.write_str(" Write the change into the values, or add take_over: true to drop it.")
        }
    }
}

/// An approver nobody is yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingApprover {
    pub org: String,
    pub environment: String,
    pub approver: NamedApproverEntry,
}

/// What the values do.
#[derive(Debug, Clone, Default)]
pub struct Comparison {
    pub created: Vec<Change>,
    pub taken_over: Vec<Change>,
    pub changed: Vec<Change>,
    /// Items whose record alone is written.
    pub recorded: Vec<Change>,
    /// Items that go back to the UI, with their settings (`None`: gone).
    pub released: Vec<(ItemKey, Option<Value>)>,
    pub waiting: Vec<WaitingApprover>,
    /// Any refusal: the start writes nothing.
    pub refused: Vec<Refusal>,
    /// Changes the start undoes. The start goes on; the check fails on the
    /// ones not accepted.
    pub edited_outside: Vec<EditedOutside>,
    /// One line for each Org and Project the values name that does not
    /// exist.
    pub missing: Vec<String>,
}

impl Comparison {
    /// The start would write nothing.
    pub fn is_empty(&self) -> bool {
        self.refused.is_empty() && self.released.is_empty() && self.changes().next().is_none()
    }

    /// Every item the start writes.
    pub fn changes(&self) -> impl Iterator<Item = &Change> {
        self.created
            .iter()
            .chain(&self.taken_over)
            .chain(&self.changed)
            .chain(&self.recorded)
    }

    /// Why `config check` fails, one line each; empty when it passes. It is
    /// stricter than the start, which goes on over an edit made outside.
    pub fn check_failures(&self) -> Vec<String> {
        self.refused
            .iter()
            .map(Refusal::to_string)
            .chain(
                self.edited_outside
                    .iter()
                    .filter(|e| !e.accepted)
                    .map(EditedOutside::to_string),
            )
            .collect()
    }

    /// One line for each approver who waits on an Environment that goes back
    /// to the UI. Only the chart's record binds a waiting entry, so from then
    /// on nothing does.
    pub fn left_waiting(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (key, settings) in &self.released {
            let approvers = settings.as_ref().and_then(|s| s["approvers"].as_array());
            for a in approvers.into_iter().flatten().filter_map(Value::as_str) {
                if let Some(waits) = NamedApproverEntry::parse_waiting(a) {
                    out.push(format!(
                        "{key} keeps the approver `{}` ({}), who was not found, and nobody can \
                         approve through that entry, also once they are known. Replace it by hand \
                         on the Environment's page.",
                        waits.name,
                        waits.kind.as_str().replace('_', " "),
                    ));
                }
            }
        }
        out
    }

    fn add(&mut self, change: Change, take_over: bool) {
        if !change.edited_outside.is_empty() {
            self.edited_outside.push(EditedOutside {
                key: change.key.clone(),
                parts: change.edited_outside.clone(),
                accepted: take_over,
            });
        }
        match change.kind {
            ChangeKind::Created => self.created.push(change),
            ChangeKind::TakenOver => self.taken_over.push(change),
            ChangeKind::Changed => self.changed.push(change),
            ChangeKind::Recorded => self.recorded.push(change),
        }
    }

    fn refuse(&mut self, key: ItemKey, why: impl Into<String>) {
        self.refused.push(Refusal {
            key,
            why: why.into(),
        });
    }
}

/// What `values` do to `state` at `now_ms`.
pub fn compare(values: &OrgSettings, state: &ChartState, now_ms: i64) -> Comparison {
    let mut out = Comparison::default();
    let records: HashMap<&ItemKey, &ItemRecord> =
        state.records.iter().map(|r| (&r.key, r)).collect();
    let mut kept: HashSet<ItemKey> = HashSet::new();
    for entry in &values.environments {
        let key = entry.key();
        environment(entry, state, records.get(&key).copied(), now_ms, &mut out);
        kept.insert(key);
    }
    for entry in &values.policies {
        let key = entry.key();
        policy(entry, state, records.get(&key).copied(), &mut out);
        kept.insert(key);
    }
    too_many_policies(values, state, &records, &mut out);
    for record in &state.records {
        if !kept.contains(&record.key) {
            let settings = stored_settings(&record.key, state);
            out.released.push((record.key.clone(), settings));
        }
    }
    out.missing = missing(values, state);
    out
}

fn stored_environment<'a>(key: &ItemKey, state: &'a ChartState) -> Option<&'a StoredEnvironment> {
    state
        .environments
        .iter()
        .find(|e| e.environment.org == key.org && e.environment.name == key.name)
}

fn stored_policy<'a>(key: &ItemKey, state: &'a ChartState) -> Option<&'a StoredPolicy> {
    state.policies.iter().find(|p| {
        p.scope.org() == key.org
            && p.name == key.name
            && p.scope.project().map(project_name_key) == key.project
    })
}

/// What is stored for `key`, as a [`Change`] shows it.
fn stored_settings(key: &ItemKey, state: &ChartState) -> Option<Value> {
    match key.kind {
        ItemKind::Environment => {
            stored_environment(key, state).map(|e| with_approvers(&e.environment, &e.grants))
        }
        ItemKind::Policy => stored_policy(key, state).map(|p| policy_settings(&p.body)),
    }
}

fn with_approvers(env: &OrgEnvironment, grants: &[EnvironmentProjectPrivilegeGrant]) -> Value {
    let mut settings = environment_settings(env, grants);
    settings["approvers"] = env.protection.approvers.clone().into();
    settings
}

fn policy_settings(policy: &Policy) -> Value {
    serde_json::to_value(policy).unwrap_or_default()
}

const CLASH: &str = "exists in the UI. Add take_over: true to hand it to the chart, or take it \
                     out of the values.";

fn dropped(parts: &[String]) -> String {
    format!(
        "has settings from the UI that its entry does not mention: {}. Write each into the \
         entry, or reset it in the UI first; a take-over never drops a setting silently.",
        parts.join(", ")
    )
}

fn environment(
    entry: &EnvironmentEntry,
    state: &ChartState,
    record: Option<&ItemRecord>,
    now_ms: i64,
    out: &mut Comparison,
) {
    let key = entry.key();
    let org = &entry.environment.org;
    let stored = stored_environment(&key, state);
    let stored_list: &[String] = stored.map_or(&[], |s| &s.environment.protection.approvers);
    let before: &[RecordedApprover] = record.map_or(&[], |r| &r.approvers);
    let approvers = state
        .approvers
        .bind(org, &entry.approvers, before, stored_list, now_ms);
    let left_at = state.approvers.left_at(org);
    let mut environment = entry.environment.clone();
    environment.protection.approvers = approver_list(
        &approvers,
        &environment.protection.approval_gate,
        stored_list,
        &left_at,
    );
    for a in &approvers {
        if a.id.is_none() || a.left(&environment.protection.approvers, &left_at) {
            out.waiting.push(WaitingApprover {
                org: org.clone(),
                environment: key.name.clone(),
                approver: a.named(),
            });
        }
    }

    let new = with_approvers(&environment, &entry.grants);
    let old = stored.map(|s| with_approvers(&s.environment, &s.grants));
    let mut edited_outside = Vec::new();
    let kind = match (&old, record) {
        (None, None) => {
            if let Err(e) = NewOrgEnvironmentName::parse(&key.name) {
                return out.refuse(key, format!("cannot be created: {e}."));
            }
            ChangeKind::Created
        }
        (Some(_), None) if !entry.take_over => return out.refuse(key, CLASH),
        (Some(old), None) => {
            let mut parts: Vec<String> = entry
                .left_out
                .iter()
                .filter(|p| **p != "/privileges" && old.pointer(p) != new.pointer(p))
                .map(|p| shown(p))
                .collect();
            for g in stored.map_or(&[][..], |s| &s.grants) {
                let project = project_name_key(&g.project);
                if !entry
                    .grants
                    .iter()
                    .any(|e| project_name_key(&e.project) == project)
                {
                    parts.push(format!("privileges of project {project}"));
                }
            }
            if !parts.is_empty() {
                return out.refuse(key, dropped(&parts));
            }
            ChangeKind::TakenOver
        }
        (None, Some(_)) => {
            edited_outside.push("it was deleted".to_string());
            ChangeKind::Changed
        }
        (Some(old), Some(record)) if *old == new => {
            if record.approvers == approvers && record.written == without_approvers(&new) {
                return;
            }
            ChangeKind::Recorded
        }
        (Some(old), Some(record)) => {
            edited_outside = differing(&record.written, old, ENVIRONMENT_PARTS);
            // The gate as it was written decides who held a place then.
            let gate = stored.map(|s| &s.environment.protection.approval_gate);
            let expected = approver_list(
                &record.approvers,
                gate.unwrap_or(&environment.protection.approval_gate),
                stored_list,
                &left_at,
            );
            if expected != stored_list {
                edited_outside.push("approvers".into());
            }
            ChangeKind::Changed
        }
    };
    out.add(
        Change {
            key,
            kind,
            target: Target::Environment {
                environment: Box::new(environment),
                grants: entry.grants.clone(),
                approvers,
            },
            old,
            new,
            edited_outside,
        },
        entry.take_over,
    );
}

fn without_approvers(settings: &Value) -> Value {
    let mut settings = settings.clone();
    if let Some(m) = settings.as_object_mut() {
        m.remove("approvers");
    }
    settings
}

fn policy(
    entry: &PolicyEntry,
    state: &ChartState,
    record: Option<&ItemRecord>,
    out: &mut Comparison,
) {
    let key = entry.key();
    let stored = stored_policy(&key, state);
    let new = policy_settings(&entry.policy);
    let old = stored.map(|p| policy_settings(&p.body));
    let mut edited_outside = Vec::new();
    let kind = match (&old, record) {
        (None, None) => ChangeKind::Created,
        (Some(_), None) if !entry.take_over => return out.refuse(key, CLASH),
        (Some(old), None) => {
            let parts: Vec<String> = entry
                .left_out
                .iter()
                // A body is `rules` or a `setting`: the entry has one of
                // them, so it says what becomes of the other.
                .filter(|p| !matches!(**p, "/rules" | "/setting"))
                .filter(|p| old.pointer(p) != new.pointer(p))
                .map(|p| shown(p))
                .collect();
            if !parts.is_empty() {
                return out.refuse(key, dropped(&parts));
            }
            ChangeKind::TakenOver
        }
        (None, Some(_)) => {
            edited_outside.push("it was deleted".to_string());
            ChangeKind::Changed
        }
        (Some(old), Some(record)) if *old == new => {
            if record.written == new {
                return;
            }
            ChangeKind::Recorded
        }
        (Some(old), Some(record)) => {
            edited_outside = differing(&record.written, old, POLICY_PARTS);
            ChangeKind::Changed
        }
    };
    out.add(
        Change {
            key,
            kind,
            target: Target::Policy {
                project: entry.project.clone(),
                policy: Box::new(entry.policy.clone()),
                stored: stored.map(|p| (p.id.clone(), p.version)),
            },
            old,
            new,
            edited_outside,
        },
        entry.take_over,
    );
}

/// Refuse a scope that would hold more Policies than the API lets it: each
/// is compiled again at every Run admission. One the chart had before is not
/// new, so what the UI holds never refuses a restart with the same values.
fn too_many_policies(
    values: &OrgSettings,
    state: &ChartState,
    records: &HashMap<&ItemKey, &ItemRecord>,
    out: &mut Comparison,
) {
    let mut scopes: HashMap<(String, Option<String>), (usize, ItemKey)> = HashMap::new();
    for entry in &values.policies {
        let key = entry.key();
        if stored_policy(&key, state).is_none() && !records.contains_key(&key) {
            let scope = (key.org.clone(), key.project.clone());
            scopes.entry(scope).or_insert((0, key)).0 += 1;
        }
    }
    for ((org, project), (new, first)) in scopes {
        let live = state
            .policies
            .iter()
            .filter(|p| p.scope.org() == org && p.scope.project().map(project_name_key) == project)
            .count();
        if live + new > MAX_POLICIES_PER_SCOPE {
            out.refuse(
                first,
                format!(
                    "and the other new Policies beside it make {}; an org or a project may \
                     have {MAX_POLICIES_PER_SCOPE}.",
                    live + new
                ),
            );
        }
    }
}

/// A line for each Org and Project that is named and does not exist, which
/// is where a misspelt name shows.
fn missing(values: &OrgSettings, state: &ChartState) -> Vec<String> {
    let mut lines = Vec::new();
    for org in &values.orgs {
        if state.orgs.contains(org) {
            continue;
        }
        let near = state.orgs.iter().find(|o| o.eq_ignore_ascii_case(org));
        lines.push(match near {
            Some(near) => format!(
                "org `{org}` does not exist, and `{near}` does: they are two orgs, and these \
                 settings are not `{near}`'s"
            ),
            None => format!(
                "org `{org}` does not exist yet: its settings do nothing until a repository of it \
                 is enabled"
            ),
        });
    }
    let grants = values.environments.iter().flat_map(|e| {
        e.grants
            .iter()
            .map(|g| (e.environment.org.as_str(), g.project.as_str()))
    });
    let scopes = values
        .policies
        .iter()
        .filter_map(|p| Some((p.org.as_str(), p.project.as_deref()?)));
    let mut said = HashSet::new();
    for (org, project) in grants.chain(scopes) {
        let key = project_name_key(project);
        let exists = state
            .projects
            .iter()
            .any(|(o, p)| o == org && project_name_key(p) == key);
        if !exists && said.insert((org, key)) {
            lines.push(format!(
                "org `{org}` has no project `{project}` yet: what the values say for it does \
                 nothing until the repository is enabled"
            ));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(entry: &str) -> OrgSettings {
        OrgSettings::parse(&format!(
            "org_settings: [{{org: acme, environments: [{{name: production, \
             approvers: [], protection: {{allowed_refs: []}}, {entry}}}]}}]"
        ))
        .unwrap()
    }

    /// The state after `values` were applied, as the UI's when `record` is
    /// false.
    fn applied(values: &OrgSettings, record: bool) -> ChartState {
        let out = compare(values, &ChartState::default(), 1);
        let change = &out.created[0];
        let Target::Environment {
            environment,
            grants,
            approvers,
        } = change.target.clone()
        else {
            panic!("{change:?}");
        };
        ChartState {
            environments: vec![StoredEnvironment {
                environment: *environment,
                grants,
            }],
            records: record
                .then(|| ItemRecord {
                    key: change.key.clone(),
                    written: change.written(),
                    approvers,
                    applied_at: 1,
                })
                .into_iter()
                .collect(),
            ..ChartState::default()
        }
    }

    /// Without `take_over` a UI item refuses; with it, a part or a grant the
    /// entry does not mention refuses by name, and what the entry says wins.
    #[test]
    fn a_take_over_never_drops_a_ui_setting() {
        let ui = applied(
            &values("description: old, privileges: [{project: Web, permit_k8s_overlay: true}]"),
            false,
        );
        let clash = compare(&values(""), &ui, 2);
        assert!(clash.refused[0]
            .to_string()
            .starts_with("acme: Environment `production` exists in the UI. Add take_over: true"));
        let dropped = compare(&values("take_over: true"), &ui, 2);
        let why = dropped.refused[0].to_string();
        assert!(
            why.contains("description, privileges of project web."),
            "{why}"
        );
        let said = compare(
            &values("take_over: true, description: new, privileges: [{project: web}]"),
            &ui,
            2,
        );
        assert!(said.refused.is_empty(), "{:?}", said.refused);
        assert_eq!(said.taken_over.len(), 1);
    }

    /// An edit an older server let someone make fails the check by name
    /// until `take_over` accepts its loss; a change of the values alone does
    /// not, and neither does an edit that says what the values say.
    #[test]
    fn an_edit_made_outside_fails_the_check() {
        let v1 = values("description: one");
        let mut state = applied(&v1, true);
        assert!(compare(&v1, &state, 2).is_empty());
        let v2 = compare(&values("description: two"), &state, 2);
        assert_eq!((v2.changed.len(), v2.check_failures().len()), (1, 0));

        state.environments[0].environment.description = "edited".into();
        let undone = compare(&v1, &state, 2);
        assert!(undone.refused.is_empty());
        assert_eq!(undone.edited_outside[0].parts, ["description"]);
        assert_eq!(undone.check_failures().len(), 1);
        let accepted = compare(&values("description: one, take_over: true"), &state, 2);
        assert_eq!(
            (accepted.changed.len(), accepted.check_failures().len()),
            (1, 0)
        );
        let agreed = compare(&values("description: edited"), &state, 2);
        assert_eq!(
            (agreed.recorded.len(), agreed.check_failures().len()),
            (1, 0)
        );
    }
}
