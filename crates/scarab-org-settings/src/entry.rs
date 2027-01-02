//! The chart's values as they are written: `org_settings`, one entry per
//! Org. An unknown key refuses the file, and so does an Environment without
//! `approvers` or `protection.allowed_refs`: their defaults are the loosest
//! values, so a deleted line must not mean them (ADR-0101 §1).

use std::collections::HashSet;

use scarab_forge::project_name_key;
use scarab_identity::{ApproverKind, NamedApproverEntry, MAX_APPROVER_NAME_CHARS};
use scarab_policy::ir::{compile, Level};
use scarab_policy::policy::Policy;
use scarab_project::{
    normalize_display_name, ApprovalGateRules, EnvironmentId, EnvironmentProjectEligibility,
    EnvironmentProjectPrivilegeGrant, EnvironmentProtectionRules, ImageGrant, MissingGateMode,
    NewEnvironmentProjectEligibility, OrgEnvironment, ReplaceWaitingRuns, SelfApproval,
    UnknownStarter, DEFAULT_MAX_APPROVAL_AGE_S, ENVIRONMENT_ID_RANDOM_CHARS,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::settings::{ENVIRONMENT_PARTS, POLICY_PARTS};

/// Why the chart's values were refused.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// Not the YAML this file is: a syntax error, an unknown key, a missing
    /// one, a value of the wrong type.
    #[error(transparent)]
    Yaml(#[from] scarab_yaml::Error),
    /// An entry breaks a rule. The message starts with where it is.
    #[error("{0}")]
    Invalid(String),
}

/// What kind of item the chart owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ItemKind {
    Environment,
    Policy,
}

impl ItemKind {
    /// The column value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Environment => "environment",
            Self::Policy => "policy",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Environment, Self::Policy]
            .into_iter()
            .find(|k| k.as_str() == s)
    }
}

/// Which item: one Environment, or one Policy of an Org or of a Project.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ItemKey {
    pub org: String,
    pub kind: ItemKind,
    /// The Project a Policy belongs to, by its name's key; `None` for an
    /// Org's Policy and for an Environment.
    pub project: Option<String>,
    pub name: String,
}

impl ItemKey {
    pub fn environment(org: &str, name: &str) -> Self {
        Self {
            org: org.to_string(),
            kind: ItemKind::Environment,
            project: None,
            name: name.to_string(),
        }
    }

    /// The Policy `name` of `org`, or of its `project` in any letter case.
    pub fn policy(org: &str, project: Option<&str>, name: &str) -> Self {
        Self {
            org: org.to_string(),
            kind: ItemKind::Policy,
            project: project.map(project_name_key),
            name: name.to_string(),
        }
    }
}

impl std::fmt::Display for ItemKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.kind {
            ItemKind::Environment => "Environment",
            ItemKind::Policy => "Policy",
        };
        match &self.project {
            None => write!(f, "{}: {what} `{}`", self.org, self.name),
            Some(p) => write!(f, "{}: {what} `{}` of project `{p}`", self.org, self.name),
        }
    }
}

/// An Environment as the chart writes it.
#[derive(Debug, Clone)]
pub struct EnvironmentEntry {
    /// Every part, with a new Environment's default where the entry says
    /// nothing. Its id, stamps and approvers are not the entry's.
    pub environment: OrgEnvironment,
    pub approvers: Vec<NamedApproverEntry>,
    pub grants: Vec<EnvironmentProjectPrivilegeGrant>,
    pub take_over: bool,
    /// The parts the entry says nothing about, as JSON pointers into the
    /// settings.
    pub(crate) left_out: Vec<&'static str>,
}

/// A Policy as the chart writes it.
#[derive(Debug, Clone)]
pub struct PolicyEntry {
    pub org: String,
    /// The Project as the entry spells it; `None` for an Org's Policy.
    pub project: Option<String>,
    pub policy: Policy,
    pub take_over: bool,
    pub(crate) left_out: Vec<&'static str>,
}

/// The chart's values, read and checked on their own.
#[derive(Debug, Clone, Default)]
pub struct OrgSettings {
    pub environments: Vec<EnvironmentEntry>,
    pub policies: Vec<PolicyEntry>,
    /// Every Org with an entry.
    pub orgs: Vec<String>,
    /// SHA-256 of the text, in hex.
    pub hash: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDoc {
    #[serde(default)]
    org_settings: Option<Vec<RawOrg>>,
}

/// The file whose items all go back to the UI.
const EMPTY: &str = "write `org_settings: []` to hand every item back to the UI";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOrg {
    org: String,
    #[serde(default)]
    environments: Vec<RawEnvironment>,
    #[serde(default)]
    policies: Vec<Value>,
    #[serde(default)]
    project_policies: Vec<RawProjectPolicies>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProjectPolicies {
    project: String,
    policies: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEnvironment {
    name: String,
    #[serde(default)]
    take_over: bool,
    display_name: Option<String>,
    description: Option<String>,
    eligibility: Option<RawEligibility>,
    approvers: Vec<RawApprover>,
    protection: RawProtection,
    #[serde(default)]
    privileges: Vec<RawPrivileges>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawApprover {
    kind: ApproverKind,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEligibility {
    #[serde(default)]
    all_projects: bool,
    #[serde(default)]
    projects: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProtection {
    allowed_refs: Vec<String>,
    wait_timer_s: Option<u32>,
    require_reason: Option<bool>,
    approval_gate: Option<RawApprovalGate>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawApprovalGate {
    missing_gate_mode: Option<RawMissingGateMode>,
    added_gate_expiry_s: Option<u32>,
    required_approvals: Option<u32>,
    max_approval_age_s: Option<u32>,
    replace_waiting_runs: Option<RawReplaceWaitingRuns>,
    self_approval: Option<RawSelfApproval>,
    unknown_starter: Option<RawUnknownStarter>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawMissingGateMode {
    Add,
    Refuse,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawReplaceWaitingRuns {
    Allow,
    Refuse,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawSelfApproval {
    Allow,
    Refuse,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawUnknownStarter {
    TwoApprovals,
    UsualApprovals,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPrivileges {
    project: String,
    #[serde(default)]
    permit_k8s_overlay: bool,
    #[serde(default)]
    privileged_images: Vec<RawImage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawImage {
    image_digest: String,
    #[serde(default)]
    privileged: bool,
    #[serde(default)]
    capabilities: Vec<String>,
}

impl OrgSettings {
    /// Read `text`, the file the chart mounts. An empty list has no items,
    /// so everything the chart owned is released. Text without the list is
    /// refused: a template that rendered nothing must not release it.
    pub fn parse(text: &str) -> Result<Self, SettingsError> {
        if scarab_yaml::holds_no_document(text) {
            return Err(SettingsError::Invalid(format!(
                "the YAML holds no document; {EMPTY}"
            )));
        }
        // Read twice: into the types, whose errors name the line, and as
        // JSON, which still says which keys were written.
        let written: Value = scarab_yaml::from_str(text)?;
        let empty_map = Value::Object(Default::default());
        let doc = if written == json!({ "org_settings": empty_map }) {
            RawDoc {
                org_settings: Some(Vec::new()),
            }
        } else {
            scarab_yaml::from_str(text)?
        };
        let Some(orgs) = doc.org_settings else {
            return Err(SettingsError::Invalid(format!(
                "`org_settings` is missing or has no value; {EMPTY}"
            )));
        };
        if holds_nul(&written) {
            return Err(SettingsError::Invalid(
                "org_settings: text may not hold the NUL character".into(),
            ));
        }
        let mut settings = Self {
            hash: hex(&Sha256::digest(text.as_bytes())),
            ..Self::default()
        };
        for (i, org) in orgs.into_iter().enumerate() {
            let at = format!("org_settings[{i}]");
            if settings.orgs.contains(&org.org) {
                return Err(invalid(&at, "this org has another entry above"));
            }
            settings.orgs.push(org.org.clone());
            settings.add_org(org, &at, &written["org_settings"][i])?;
        }
        Ok(settings)
    }

    fn add_org(&mut self, org: RawOrg, at: &str, written: &Value) -> Result<(), SettingsError> {
        let mut names = HashSet::new();
        for (i, raw) in org.environments.into_iter().enumerate() {
            let at = format!("{at}.environments[{i}]");
            if !names.insert(raw.name.clone()) {
                return Err(invalid(&at, "this org has this Environment twice"));
            }
            let left_out = left_out(&written["environments"][i], ENVIRONMENT_PARTS);
            self.environments
                .push(environment(&org.org, raw, left_out).map_err(|e| invalid(&at, &e))?);
        }
        self.add_policies(&org.org, None, org.policies, &format!("{at}.policies"))?;
        let mut projects = HashSet::new();
        for (i, raw) in org.project_policies.into_iter().enumerate() {
            let at = format!("{at}.project_policies[{i}]");
            project_name(&raw.project).map_err(|e| invalid(&at, &e))?;
            if !projects.insert(project_name_key(&raw.project)) {
                return Err(invalid(&at, "this org has this project twice"));
            }
            self.add_policies(
                &org.org,
                Some(&raw.project),
                raw.policies,
                &format!("{at}.policies"),
            )?;
        }
        Ok(())
    }

    fn add_policies(
        &mut self,
        org: &str,
        project: Option<&str>,
        policies: Vec<Value>,
        at: &str,
    ) -> Result<(), SettingsError> {
        let level = match project {
            None => Level::Org,
            Some(_) => Level::Project,
        };
        let mut names = HashSet::new();
        for (i, written) in policies.into_iter().enumerate() {
            let at = format!("{at}[{i}]");
            let (policy, take_over) =
                policy(written.clone(), level).map_err(|e| invalid(&at, &e))?;
            if !names.insert(policy.name.clone()) {
                return Err(invalid(&at, "a Policy of this name is above"));
            }
            self.policies.push(PolicyEntry {
                org: org.to_string(),
                project: project.map(str::to_string),
                policy,
                take_over,
                left_out: left_out(&written, POLICY_PARTS),
            });
        }
        Ok(())
    }
}

impl EnvironmentEntry {
    pub fn key(&self) -> ItemKey {
        ItemKey::environment(&self.environment.org, &self.environment.name)
    }
}

impl PolicyEntry {
    pub fn key(&self) -> ItemKey {
        ItemKey::policy(&self.org, self.project.as_deref(), &self.policy.name)
    }
}

fn invalid(at: &str, why: &str) -> SettingsError {
    SettingsError::Invalid(format!("{at}: {why}"))
}

/// Which of `parts` `written` does not have. `null` is not having it.
fn left_out(written: &Value, parts: &[&'static str]) -> Vec<&'static str> {
    parts
        .iter()
        .copied()
        .filter(|p| written.pointer(p).is_none_or(Value::is_null))
        .collect()
}

fn environment(
    org: &str,
    raw: RawEnvironment,
    left_out: Vec<&'static str>,
) -> Result<EnvironmentEntry, String> {
    let approvers = raw
        .approvers
        .into_iter()
        .map(approver)
        .collect::<Result<Vec<_>, _>>()?;
    let protection = protection(raw.protection, &approvers)?;
    let eligibility = match raw.eligibility {
        None => EnvironmentProjectEligibility::default(),
        Some(e) if e.all_projects && !e.projects.is_empty() => {
            return Err("eligibility has `all_projects` or `projects`, not both".into())
        }
        Some(e) if e.all_projects => EnvironmentProjectEligibility::AllProjects,
        Some(e) => EnvironmentProjectEligibility::Projects(e.projects),
    };
    let eligibility =
        NewEnvironmentProjectEligibility::parse(eligibility).map_err(|e| e.to_string())?;
    let environment = OrgEnvironment {
        // Given when the Environment is created.
        id: EnvironmentId::from_random_bytes([0; ENVIRONMENT_ID_RANDOM_CHARS]),
        org: org.to_string(),
        name: raw.name,
        display_name: normalize_display_name(raw.display_name.as_deref()),
        description: raw.description.unwrap_or_default(),
        protection,
        eligibility: (*eligibility).clone(),
        created_at: 0,
        updated_at: 0,
        updated_by: String::new(),
    };
    environment.validate().map_err(|e| e.to_string())?;
    let mut projects = HashSet::new();
    let mut grants = Vec::with_capacity(raw.privileges.len());
    for p in raw.privileges {
        project_name(&p.project)?;
        if !projects.insert(project_name_key(&p.project)) {
            return Err(format!("privileges has project `{}` twice", p.project));
        }
        grants.push(EnvironmentProjectPrivilegeGrant {
            org: org.to_string(),
            environment: environment.name.clone(),
            project: p.project,
            privileged_images: images(p.privileged_images)?,
            permit_k8s_overlay: p.permit_k8s_overlay,
        });
    }
    Ok(EnvironmentEntry {
        environment,
        approvers,
        grants,
        take_over: raw.take_over,
        left_out,
    })
}

fn approver(raw: RawApprover) -> Result<NamedApproverEntry, String> {
    let name = raw.name.trim();
    if name.is_empty() || name.chars().count() > MAX_APPROVER_NAME_CHARS {
        return Err(format!(
            "an approver's name has 1 to {MAX_APPROVER_NAME_CHARS} characters"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("an approver's name must not hold control characters".into());
    }
    Ok(NamedApproverEntry {
        kind: raw.kind,
        name: name.to_string(),
    })
}

fn protection(
    raw: RawProtection,
    approvers: &[NamedApproverEntry],
) -> Result<EnvironmentProtectionRules, String> {
    if raw.allowed_refs.iter().any(|r| r.trim().is_empty()) {
        return Err("an allowed ref must not be empty; `allowed_refs: []` is any ref".into());
    }
    let gate = raw.approval_gate.unwrap_or_default();
    let approval_gate = ApprovalGateRules {
        missing_gate: match gate.missing_gate_mode {
            None | Some(RawMissingGateMode::Add) => MissingGateMode::Add,
            Some(RawMissingGateMode::Refuse) => MissingGateMode::Refuse,
        },
        added_gate_expiry_s: gate.added_gate_expiry_s,
        required_approvals: gate.required_approvals,
        max_approval_age_s: gate
            .max_approval_age_s
            .unwrap_or(DEFAULT_MAX_APPROVAL_AGE_S),
        replace_waiting_runs: match gate.replace_waiting_runs {
            None | Some(RawReplaceWaitingRuns::Allow) => ReplaceWaitingRuns::Allow,
            Some(RawReplaceWaitingRuns::Refuse) => ReplaceWaitingRuns::Refuse,
        },
        self_approval: match gate.self_approval {
            None | Some(RawSelfApproval::Allow) => SelfApproval::Allow,
            Some(RawSelfApproval::Refuse) => SelfApproval::Refuse,
        },
        unknown_starter: match gate.unknown_starter {
            None | Some(RawUnknownStarter::TwoApprovals) => UnknownStarter::TwoApprovals,
            Some(RawUnknownStarter::UsualApprovals) => UnknownStarter::UsualApprovals,
        },
    };
    // Held to the count it would have with everyone found: a person counts
    // as one, also while they wait.
    let as_found: Vec<String> = approvers
        .iter()
        .map(|a| match a.kind {
            ApproverKind::Person => a.name.clone(),
            ApproverKind::Group | ApproverKind::ForgeGroup => a.waiting(),
        })
        .collect();
    approval_gate
        .validate(&as_found)
        .map_err(|e| e.to_string())?;
    let wait_timer_s = raw.wait_timer_s.unwrap_or_default();
    if wait_timer_s > 0 && approvers.is_empty() {
        return Err("a wait timer needs approvers: add one, or leave the timer out".into());
    }
    let seconds = [
        Some(wait_timer_s),
        approval_gate.added_gate_expiry_s,
        approval_gate.required_approvals,
        Some(approval_gate.max_approval_age_s),
    ];
    if seconds.into_iter().flatten().any(|v| v > i32::MAX as u32) {
        return Err(format!("a protection number is at most {}", i32::MAX));
    }
    Ok(EnvironmentProtectionRules {
        approvers: Vec::new(),
        allowed_refs: raw.allowed_refs,
        wait_timer_s,
        require_reason: raw.require_reason.unwrap_or_default(),
        approval_gate,
    })
}

/// A grant's images. Admission compares the image's `@sha256:…` part with
/// the digest exactly, so anything else could never match.
fn images(raw: Vec<RawImage>) -> Result<Vec<ImageGrant>, String> {
    let mut images: Vec<ImageGrant> = Vec::with_capacity(raw.len());
    for g in raw {
        let hex = g.image_digest.strip_prefix("sha256:").unwrap_or("");
        if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("an image_digest is written `sha256:<hex>`".into());
        }
        if images.iter().any(|i| i.image_digest == g.image_digest) {
            return Err("an image_digest is listed twice for one project".into());
        }
        images.push(ImageGrant {
            image_digest: g.image_digest,
            privileged: g.privileged,
            capabilities: g.capabilities,
        });
    }
    Ok(images)
}

/// The Policy `written` holds beside `take_over`, compiled for `level`.
fn policy(mut written: Value, level: Level) -> Result<(Policy, bool), String> {
    let take_over = match written.as_object_mut().and_then(|m| m.remove("take_over")) {
        None => false,
        Some(Value::Bool(b)) => b,
        Some(_) => return Err("`take_over` is `true` or `false`".into()),
    };
    let policy = Policy::from_json(written)?;
    compile(&policy, level).map_err(|ds| {
        let lines: Vec<String> = ds.iter().map(|d| format!("- {d}")).collect();
        format!("the Policy does not compile:\n{}", lines.join("\n"))
    })?;
    Ok((policy, take_over))
}

fn project_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('/') || name.chars().any(|c| c.is_control() || c == ' ') {
        return Err("a project is a repository's name, without its owner".into());
    }
    Ok(())
}

fn holds_nul(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains('\0'),
        Value::Array(items) => items.iter().any(holds_nul),
        Value::Object(m) => m.iter().any(|(k, v)| k.contains('\0') || holds_nul(v)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENVIRONMENT: &str = "\
org_settings:
  - org: acme
    environments:
      - name: production
        approvers: [{kind: person, name: github:amy}]
        protection:
          allowed_refs: [refs/heads/main]
          approval_gate: {required_approvals: 1}
";

    fn refused(text: &str) -> String {
        OrgSettings::parse(text).expect_err(text).to_string()
    }

    /// A deleted or misspelt line refuses the file; it never reads as the
    /// loosest value.
    #[test]
    fn approvers_and_allowed_refs_are_written_and_unknown_keys_refuse() {
        assert_eq!(
            OrgSettings::parse(ENVIRONMENT).unwrap().environments.len(),
            1
        );
        for (from, to, names) in [
            (
                "        approvers: [{kind: person, name: github:amy}]\n",
                "",
                "approvers",
            ),
            (
                "          allowed_refs: [refs/heads/main]\n",
                "",
                "allowed_refs",
            ),
            ("allowed_refs", "allowed_ref", "allowed_ref"),
            (
                "name: production",
                "name: production\n        wait: 3",
                "wait",
            ),
        ] {
            let text = ENVIRONMENT.replace(from, to);
            assert_ne!(text, ENVIRONMENT);
            let why = refused(&text);
            assert!(why.contains(names), "{why}");
        }
        // Written as empty is what it says.
        let open = ENVIRONMENT
            .replace("[{kind: person, name: github:amy}]", "[]")
            .replace("[refs/heads/main]", "[]")
            .replace(
                "{required_approvals: 1}",
                "{unknown_starter: usual_approvals}",
            );
        let open = &OrgSettings::parse(&open).unwrap().environments[0];
        assert!(open.approvers.is_empty());
        assert_eq!(
            open.environment.protection.approval_gate.unknown_starter,
            UnknownStarter::UsualApprovals
        );
    }

    /// Only a list that is there and empty hands everything back. A file a
    /// template left empty, or a list without a value, is a mistake.
    #[test]
    fn nothing_written_is_not_an_empty_list() {
        for text in [
            "",
            "# scarab.orgSettings\n",
            "{}",
            "org_settings:",
            "org_settings: null",
        ] {
            let why = refused(text);
            assert!(why.contains("`org_settings: []`"), "{text:?}: {why}");
        }
        for text in ["org_settings: []", "org_settings: {}"] {
            let settings = OrgSettings::parse(text).unwrap();
            assert!(settings.orgs.is_empty(), "{text}");
        }
    }

    /// More approvals than people could give would hold every gate, also
    /// once everyone is found.
    #[test]
    fn a_count_no_list_can_meet_refuses() {
        let why = refused(&ENVIRONMENT.replace("required_approvals: 1", "required_approvals: 2"));
        assert!(why.contains("environments[0]"), "{why}");
    }

    /// A Policy that does not compile, or has a key the engine does not
    /// know, refuses here and not when a Run is created.
    #[test]
    fn a_policy_is_compiled() {
        let good = "\
org_settings:
  - org: acme
    policies:
      - name: no-prod
        take_over: true
        checkpoint: run.create
        rules: [{when: 'true', effect: deny, message: no}]
";
        let settings = OrgSettings::parse(good).unwrap();
        assert!(settings.policies[0].take_over);
        assert!(refused(&good.replace("'true'", "'no.such'")).contains("policies[0]"));
        assert!(refused(&good.replace("checkpoint:", "checkpont:")).contains("policies[0]"));
    }
}
