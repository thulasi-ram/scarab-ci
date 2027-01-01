//! What an org's repositories set differently from the org, and whether each
//! makes the org's rules weaker, stricter, or replaces a value of the org's with
//! the repository's own. It reads nothing: the callers give it what is stored.

use std::collections::{BTreeSet, HashMap};

use scarab_cloud_identity::CloudIdentity;
use scarab_db_postgres::{
    Change, ChangeOf, RepositorySettings, Stamped, StoredRepository, Unscoped,
};
use scarab_forge::project_name_key;
use scarab_policy::evaluate::{leaves_out, LeftOut};
use scarab_policy::policy::{Body, Mode, TypedSetting};
use scarab_policy::store::{PolicyScope, StoredPolicy};
use scarab_project::{
    effective_protection, EnvironmentProjectOverlay, EnvironmentProjectPrivilegeGrant,
    EnvironmentProtectionRules, OrgEnvironment,
};
use scarab_secrets::SecretScope;

use crate::base::people::People;

/// What a difference does to the org's rules. In the order of the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Verdict {
    /// The repository may do what the org's rules keep others from.
    Weaker,
    /// The repository uses a value of its own in place of the org's.
    Different,
    /// The repository has a rule more.
    Stricter,
    /// The org sets nothing that this replaces or changes.
    Own,
}

impl Verdict {
    pub(crate) const ALL: [Self; 4] = [Self::Weaker, Self::Different, Self::Stricter, Self::Own];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Weaker => "weaker",
            Self::Different => "different",
            Self::Stricter => "stricter",
            Self::Own => "own",
        }
    }
}

/// What kind of setting differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    EnvironmentRules,
    PrivilegeGrant,
    PolicyException,
    Policy,
    CloudIdentity,
    Secret,
}

impl Kind {
    pub(crate) const ALL: [Self; 6] = [
        Self::EnvironmentRules,
        Self::PrivilegeGrant,
        Self::PolicyException,
        Self::Policy,
        Self::CloudIdentity,
        Self::Secret,
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::EnvironmentRules => "environment_rules",
            Self::PrivilegeGrant => "privilege_grant",
            Self::PolicyException => "policy_exception",
            Self::Policy => "policy",
            Self::CloudIdentity => "cloud_identity",
            Self::Secret => "secret",
        }
    }
}

/// Whether the repository is enabled in the org.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RepositoryState {
    Enabled,
    /// Enabled, and the forge no longer lets Scarab reach it.
    Unreachable,
    /// Not enabled: what it set applies again if it is.
    Left,
}

impl RepositoryState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Unreachable => "unreachable",
            Self::Left => "left",
        }
    }
}

/// When a setting was changed last, and by whom.
#[derive(Debug, Clone)]
pub(crate) enum LastChange {
    /// As it is stored.
    Known(Change),
    /// Only the security log may say.
    Logged(ChangeOf),
    /// The time is stored, and the security log may say who.
    TimeKnown { at: i64, who: ChangeOf },
}

/// One setting of one repository.
#[derive(Debug, Clone)]
pub(crate) struct Difference {
    pub repository: String,
    pub state: RepositoryState,
    pub kind: Kind,
    /// What is set: a secret's, identity's or Policy's name; the Environment's
    /// for a rule of one.
    pub name: String,
    pub environment: Option<String>,
    /// The Policy's or cloud identity's id.
    pub id: Option<String>,
    pub verdict: Verdict,
    /// What the org has, in words.
    pub org: String,
    /// What the repository has, in words.
    pub here: String,
    /// What the difference means.
    pub explanation: String,
    pub change: LastChange,
}

/// What decides a row's place in the list: the weakest first.
pub(crate) type SortKey = (Verdict, String, Kind, String, String, String);

impl Difference {
    pub(crate) fn sort_key(&self) -> SortKey {
        (
            self.verdict,
            project_name_key(&self.repository),
            self.kind,
            self.name.clone(),
            self.environment.clone().unwrap_or_default(),
            self.id.clone().unwrap_or_default(),
        )
    }

    fn judged(self, (verdict, explanation): (Verdict, &str)) -> Self {
        Self {
            verdict,
            explanation: explanation.to_string(),
            ..self
        }
    }
}

/// What is stored, for one comparison.
pub(crate) struct Stored<'a> {
    org: &'a str,
    settings: &'a RepositorySettings,
    /// By the key of each name.
    repositories: HashMap<String, &'a StoredRepository>,
    secrets: &'a [(SecretScope, Vec<String>)],
    identities: &'a [CloudIdentity],
    people: &'a People,
}

const NOT_ALLOWED_THERE: &str =
    "This does nothing now: the repository may not use the Environment.";
const NO_ENVIRONMENT: &str = "This does nothing now: the org has no Environment of this name.";

impl<'a> Stored<'a> {
    /// `secrets` are names only; it and `identities` are empty where they were
    /// not read or are not for the caller. `people` says who the
    /// [`approvers`](Self::approvers) are.
    pub(crate) fn new(
        org: &'a str,
        settings: &'a RepositorySettings,
        secrets: &'a [(SecretScope, Vec<String>)],
        identities: &'a [CloudIdentity],
        people: &'a People,
    ) -> Self {
        let repositories = settings
            .repositories
            .iter()
            .map(|r| (project_name_key(&r.project), r))
            .collect();
        Self {
            org,
            settings,
            repositories,
            secrets,
            identities,
            people,
        }
    }

    /// Every setting that a repository has of its own, the weakest first.
    pub(crate) fn compare(&self) -> Vec<Difference> {
        let mut out = Vec::new();
        out.extend(self.settings.overlays.iter().map(|o| self.overlay(o)));
        out.extend(self.settings.grants.iter().filter_map(|g| self.grant(g)));
        for policy in &self.settings.policies {
            match &policy.value.scope {
                PolicyScope::Project { project, .. } => out.push(self.own_policy(policy, project)),
                PolicyScope::Org { .. } => out.extend(self.exceptions(policy)),
            }
        }
        out.extend(self.secrets());
        out.extend(self.identities());
        out.sort_by_cached_key(Difference::sort_key);
        out
    }

    /// The stored references of the approvers that [`compare`](Self::compare)
    /// names.
    pub(crate) fn approvers(settings: &RepositorySettings) -> BTreeSet<&str> {
        let of_environments = settings
            .environments
            .iter()
            .filter(|e| {
                settings
                    .overlays
                    .iter()
                    .any(|o| o.value.environment == e.name)
            })
            .flat_map(|e| &e.protection.approvers);
        settings
            .overlays
            .iter()
            .flat_map(|o| &o.value.rules.approvers)
            .chain(of_environments)
            .map(String::as_str)
            .collect()
    }

    /// `project` as the registry spells it, or as it is stored where it is not
    /// enabled.
    fn repository(&self, project: &str) -> (String, RepositoryState) {
        match self.repositories.get(&project_name_key(project)) {
            Some(r) if r.unreachable => (r.project.clone(), RepositoryState::Unreachable),
            Some(r) => (r.project.clone(), RepositoryState::Enabled),
            None => (project.to_string(), RepositoryState::Left),
        }
    }

    fn environment(&self, name: &str) -> Option<&OrgEnvironment> {
        self.settings.environments.iter().find(|e| e.name == name)
    }

    /// Why what `project` sets in `environment` does nothing now, if it does.
    fn without_effect(&self, project: &str, environment: &str) -> Option<&'static str> {
        match self.environment(environment) {
            None => Some(NO_ENVIRONMENT),
            Some(e) if !e.eligibility.admits(project) => Some(NOT_ALLOWED_THERE),
            Some(_) => None,
        }
    }

    fn overlay(&self, overlay: &Stamped<EnvironmentProjectOverlay>) -> Difference {
        let o = &overlay.value;
        let (repository, state) = self.repository(&o.project);
        let mut org = Vec::new();
        let mut here = Vec::new();
        if let Some(env) = self.environment(&o.environment) {
            for (theirs, ours) in self.rule_changes(&env.protection, o) {
                org.push(theirs);
                here.push(ours);
            }
        }
        let verdict = match self.without_effect(&o.project, &o.environment) {
            Some(why) => (Verdict::Own, why),
            None if here.is_empty() => (Verdict::Own, "It repeats the org's rules."),
            None => (
                Verdict::Stricter,
                "The org's rules hold too. A repository can only add to them.",
            ),
        };
        if here.is_empty() {
            org.push("The Environment's rules".to_string());
            here.push("The same rules".to_string());
        }
        Difference {
            repository,
            state,
            kind: Kind::EnvironmentRules,
            name: o.environment.clone(),
            environment: Some(o.environment.clone()),
            id: None,
            verdict: Verdict::Own,
            org: org.join("; "),
            here: here.join("; "),
            explanation: String::new(),
            change: LastChange::Known(overlay.change.clone()),
        }
        .judged(verdict)
    }

    /// Each rule that `overlay` makes stricter: the org's, and what holds for
    /// the repository. Judged by what applies, not by what is written: a wait
    /// without approvers does nothing.
    fn rule_changes(
        &self,
        baseline: &EnvironmentProtectionRules,
        overlay: &EnvironmentProjectOverlay,
    ) -> Vec<(String, String)> {
        let here = effective_protection(baseline, Some(overlay));
        let mut out = Vec::new();
        // An approver of the overlay is always required, where the org's may
        // need only some of its own.
        let some_suffice = baseline
            .approval_gate
            .required_approvals
            .is_some_and(|n| (n as usize) < baseline.approvers.len());
        let required: Vec<&String> = overlay
            .rules
            .approvers
            .iter()
            .filter(|a| some_suffice || !baseline.approvers.contains(a))
            .collect();
        if !required.is_empty() {
            let theirs = match baseline.approval_gate.required_approvals {
                Some(n) if some_suffice => {
                    format!("Approvers: {n} of {}", self.names(&baseline.approvers))
                }
                _ if baseline.approvers.is_empty() => "No approvers".to_string(),
                _ => format!("Approvers: {}", self.names(&baseline.approvers)),
            };
            out.push((theirs, format!("Also required: {}", self.names(required))));
        }
        let refs = &overlay.rules.allowed_refs;
        // A layer that lists every ref of the org's, or any ref, keeps none out.
        let adds = !refs.is_empty()
            && !refs.iter().any(|r| r == "*")
            && (baseline.allowed_refs.is_empty()
                || !baseline.allowed_refs.iter().all(|r| refs.contains(r)));
        if adds {
            let theirs = if baseline.allowed_refs.is_empty() {
                "Any branch or tag".to_string()
            } else {
                format!("Refs: {}", baseline.allowed_refs.join(", "))
            };
            out.push((theirs, format!("Also must match: {}", refs.join(", "))));
        }
        let wait = |approvers: &[String], s: u32| if approvers.is_empty() { 0 } else { s };
        let theirs = wait(&baseline.approvers, baseline.wait_timer_s);
        let ours = wait(&here.approvers, here.wait_timer_s);
        if ours > theirs {
            out.push((
                format!("Wait: {}", duration(theirs)),
                format!("Wait: {}", duration(ours)),
            ));
        }
        if here.require_reason && !baseline.require_reason {
            out.push((
                "No reason needed".to_string(),
                "A reason is needed to start a run by hand".to_string(),
            ));
        }
        out
    }

    fn names<'n>(&self, approvers: impl IntoIterator<Item = &'n String>) -> String {
        let names: Vec<String> = approvers.into_iter().map(|a| self.people.name(a)).collect();
        names.join(", ")
    }

    fn grant(&self, grant: &Stamped<EnvironmentProjectPrivilegeGrant>) -> Option<Difference> {
        let g = &grant.value;
        let mut here = Vec::new();
        let privileged = g.privileged_images.iter().filter(|i| i.privileged).count();
        if privileged > 0 {
            here.push(format!("Privileged containers: {}", images(privileged)));
        }
        let capabilities: BTreeSet<&str> = g
            .privileged_images
            .iter()
            .flat_map(|i| &i.capabilities)
            .map(String::as_str)
            .collect();
        if !capabilities.is_empty() {
            let with = g
                .privileged_images
                .iter()
                .filter(|i| !i.capabilities.is_empty());
            here.push(format!(
                "Linux capabilities {}: {}",
                capabilities.into_iter().collect::<Vec<_>>().join(", "),
                images(with.count())
            ));
        }
        if g.permit_k8s_overlay {
            here.push("Raw Kubernetes settings in Steps".to_string());
        }
        // A grant that holds nothing gives nothing.
        if here.is_empty() {
            return None;
        }
        let (repository, state) = self.repository(&g.project);
        let verdict = match self.without_effect(&g.project, &g.environment) {
            Some(why) => (Verdict::Own, why),
            None => (
                Verdict::Weaker,
                "No repository has these in the Environment unless an org admin gives them to it.",
            ),
        };
        let row = Difference {
            repository,
            state,
            kind: Kind::PrivilegeGrant,
            name: g.environment.clone(),
            environment: Some(g.environment.clone()),
            id: None,
            verdict: Verdict::Own,
            org: "Not allowed".to_string(),
            here: here.join("; "),
            explanation: String::new(),
            change: LastChange::Known(grant.change.clone()),
        };
        Some(row.judged(verdict))
    }

    /// A Policy that a repository has of its own. A Policy can only deny.
    fn own_policy(&self, policy: &Stamped<StoredPolicy>, project: &str) -> Difference {
        let p = &policy.value;
        let (repository, state) = self.repository(project);
        let verdict = match p.body.mode {
            Mode::Enforce => (
                Verdict::Stricter,
                "The org's Policies hold too. A repository's Policy can only deny more.",
            ),
            Mode::Audit => (
                Verdict::Own,
                "It records what it would deny and denies nothing.",
            ),
        };
        Difference {
            repository,
            state,
            kind: Kind::Policy,
            name: p.name.clone(),
            environment: None,
            id: Some(p.id.clone()),
            verdict: Verdict::Own,
            org: "The org's Policies".to_string(),
            here: format!("Also: {}", policy_words(&p.body.body)),
            explanation: String::new(),
            change: LastChange::Known(policy.change.clone()),
        }
        .judged(verdict)
    }

    /// The repositories that a Policy of the org does not hold for.
    fn exceptions<'p>(
        &'p self,
        policy: &'p Stamped<StoredPolicy>,
    ) -> impl Iterator<Item = Difference> + 'p {
        let m = &policy.value.body.match_;
        let enabled = self
            .settings
            .repositories
            .iter()
            .map(|r| r.project.as_str());
        // A name without a wildcard is known where the repository is not, and
        // may be written twice: the first spelling stands.
        let left: HashMap<String, &str> = m
            .except_projects
            .iter()
            .rev()
            .filter(|name| !name.contains('*'))
            .filter(|name| self.repository(name).1 == RepositoryState::Left)
            .map(|name| (project_name_key(name), name.as_str()))
            .collect();
        enabled
            .chain(left.into_values())
            .filter_map(move |project| Some((project, leaves_out(m, project)?)))
            .map(move |(project, how)| self.exception(policy, project, how))
    }

    fn exception(&self, policy: &Stamped<StoredPolicy>, project: &str, how: LeftOut) -> Difference {
        let p = &policy.value;
        let verdict = match (&p.body.mode, &p.body.body, how) {
            (Mode::Audit, ..) => (
                Verdict::Own,
                "The Policy records what it would deny and denies nothing.",
            ),
            // Plugins are closed until the org's list opens them, so a
            // repository left out of the list has fewer.
            (Mode::Enforce, Body::Setting(TypedSetting::PluginsAllowed { .. }), _) => (
                Verdict::Stricter,
                "The list is what lets plugins' gates run. In this repository it allows none.",
            ),
            (Mode::Enforce, _, LeftOut::Excepted) => (
                Verdict::Weaker,
                "The Policy does not hold for this repository: its `except_projects` names it.",
            ),
            (Mode::Enforce, _, LeftOut::NotSelected) => (
                Verdict::Weaker,
                "The Policy does not hold for this repository: its `projects` names others only.",
            ),
        };
        let (repository, state) = self.repository(project);
        let environments = &p.body.match_.environments;
        let scope = if environments.is_empty() {
            String::new()
        } else {
            format!(" in {}", environments.join(", "))
        };
        Difference {
            repository,
            state,
            kind: Kind::PolicyException,
            name: p.name.clone(),
            environment: None,
            id: Some(p.id.clone()),
            verdict: Verdict::Own,
            org: format!("{}{scope}", policy_words(&p.body.body)),
            here: match how {
                LeftOut::Excepted => "Left out",
                LeftOut::NotSelected => "Not selected",
            }
            .to_string(),
            explanation: String::new(),
            change: LastChange::Known(policy.change.clone()),
        }
        .judged(verdict)
    }

    fn secrets(&self) -> Vec<Difference> {
        let all = self.secrets;
        let held: HashMap<SecretScope, BTreeSet<&str>> = all
            .iter()
            .map(|(s, keys)| {
                (
                    s.project_folded(),
                    keys.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        let mut out = Vec::new();
        for (scope, keys) in all {
            let Some(project) = scope.project() else {
                continue;
            };
            for key in keys {
                let orgs = orgs_scopes(scope)
                    .into_iter()
                    .find(|s| held.get(s).is_some_and(|keys| keys.contains(key.as_str())));
                let verdict = self.replaces(scope, project, orgs.is_some()).unwrap_or((
                    Verdict::Different,
                    "Runs of this repository get its value and not the org's.",
                ));
                let change = LastChange::Logged(self.secret_change(scope, project, key));
                let row = self.scoped(scope, Kind::Secret, key, orgs.as_ref(), change);
                out.push(row.judged(verdict));
            }
        }
        out
    }

    fn identities(&self) -> Vec<Difference> {
        let all = self.identities;
        let held: HashMap<(SecretScope, &str), &CloudIdentity> = all
            .iter()
            .map(|i| ((i.scope.project_folded(), i.name.as_str()), i))
            .collect();
        let mut out = Vec::new();
        for own in all {
            let Some(project) = own.scope.project() else {
                continue;
            };
            let orgs = orgs_scopes(&own.scope)
                .into_iter()
                .find_map(|s| held.get(&(s, own.name.as_str())).copied());
            let at = own.updated_at;
            let change = if at == own.created_at {
                LastChange::Known(Change {
                    at,
                    by: Some(own.created_by.clone()),
                })
            } else {
                let target = format!("{}/{}", self.org, own.id.as_str());
                LastChange::TimeKnown {
                    at,
                    who: ChangeOf {
                        op: "cloud_identity.update",
                        exact: own.id.as_str().len(),
                        target,
                        scope: None,
                        unscoped: Unscoped::Yes,
                        since: at,
                    },
                }
            };
            let mut row = self.scoped(
                &own.scope,
                Kind::CloudIdentity,
                own.name.as_str(),
                orgs.map(|i| &i.scope),
                change,
            );
            row.id = Some(own.id.as_str().to_string());
            row.here = format!("{}{}", row.here, identity_words(own));
            if let Some(theirs) = orgs {
                row.org = format!("{}{}", row.org, identity_words(theirs));
            }
            let verdict = self
                .replaces(&own.scope, project, orgs.is_some())
                .or_else(|| orgs.map(|theirs| identity_verdict(own, theirs)))
                .unwrap_or((Verdict::Own, ""));
            out.push(row.judged(verdict));
        }
        out
    }

    /// Why a value of a repository at `scope` stands in front of nothing of the
    /// org's; `None` when it replaces the org's.
    fn replaces(
        &self,
        scope: &SecretScope,
        project: &str,
        org_has_one: bool,
    ) -> Option<(Verdict, &'static str)> {
        let without_effect = scope
            .environment()
            .and_then(|(_, environment)| self.without_effect(project, environment));
        match without_effect {
            Some(why) => Some((Verdict::Own, why)),
            None if !org_has_one => Some((Verdict::Own, "The org has none of this name.")),
            None => None,
        }
    }

    /// A row of something a repository has at `scope`, in front of the org's at
    /// `orgs`. Its verdict is the caller's.
    fn scoped(
        &self,
        scope: &SecretScope,
        kind: Kind,
        name: &str,
        orgs: Option<&SecretScope>,
        change: LastChange,
    ) -> Difference {
        let (repository, state) = self.repository(scope.project().unwrap_or_default());
        let environment = scope.environment().map(|(_, e)| e.to_string());
        let org = match orgs.map(|s| s.environment()) {
            None => "None".to_string(),
            Some(None) => "The org's default".to_string(),
            Some(Some((_, e))) => format!("The org's for {e}"),
        };
        let here = match &environment {
            None => "Its own default".to_string(),
            Some(e) => format!("Its own for {e}"),
        };
        Difference {
            repository,
            state,
            kind,
            name: name.to_string(),
            environment,
            id: None,
            verdict: Verdict::Own,
            org,
            here,
            explanation: String::new(),
            change,
        }
    }

    /// The events that say who set a secret. One from before the scope was kept
    /// apart has `acme/web/TOKEN` both for the repository `web` and for the
    /// org's Environment `web`.
    fn secret_change(&self, scope: &SecretScope, project: &str, key: &str) -> ChangeOf {
        let (exact, since, unscoped) = match scope.environment() {
            Some((_, e)) => (
                format!("/{e}/{key}"),
                self.environment(e).map_or(0, |env| env.created_at),
                Unscoped::Yes,
            ),
            None => {
                let key_of = project_name_key(project);
                let named = self
                    .settings
                    .environments
                    .iter()
                    .any(|e| project_name_key(&e.name) == key_of);
                let unscoped = if named {
                    Unscoped::No
                } else {
                    Unscoped::UnlessDeleted {
                        environment: project.to_string(),
                    }
                };
                (format!("/{key}"), 0, unscoped)
            }
        };
        ChangeOf {
            op: "secret.put",
            target: format!("{}/{project}{exact}", self.org),
            exact: exact.chars().count(),
            scope: Some(scope.scope_key()),
            unscoped,
            since,
        }
    }
}

/// The scopes of the org that a value at `scope` stands in front of, the
/// nearest first.
fn orgs_scopes(scope: &SecretScope) -> Vec<SecretScope> {
    let mut chain = scope.resolution_chain();
    chain.retain(|s| s.project().is_none());
    chain
}

/// What a repository's identity in place of the org's does to the org's rules:
/// its mark and its library limit go with it.
fn identity_verdict(own: &CloudIdentity, orgs: &CloudIdentity) -> (Verdict, &'static str) {
    let before = (own.usable_before_approval, orgs.usable_before_approval);
    let limit = (own.only_library.is_some(), orgs.only_library.is_some());
    match (before, limit) {
        ((true, false), _) => (
            Verdict::Weaker,
            "Steps get this one before anyone approves the Run. The org's needs the approval.",
        ),
        (_, (false, true)) => (
            Verdict::Weaker,
            "Any Step may have this one. The org's is for Steps of one library.",
        ),
        ((false, true), _) => (
            Verdict::Stricter,
            "This one needs an approval of the Run. The org's does not.",
        ),
        (_, (true, false)) => (
            Verdict::Stricter,
            "This one is for Steps of one library. Any Step may have the org's.",
        ),
        _ => (
            Verdict::Different,
            "Steps of this repository sign in as its identity and not as the org's.",
        ),
    }
}

fn identity_words(i: &CloudIdentity) -> String {
    let mut out = String::new();
    if i.usable_before_approval {
        out.push_str(", before approval");
    }
    if i.only_library.is_some() {
        out.push_str(", for one library");
    }
    out
}

fn policy_words(body: &Body) -> String {
    let list = |what: &str, names: &[String]| match names {
        [] => format!("{what}: none"),
        names => format!("{what}: {}", names.join(", ")),
    };
    match body {
        Body::Rules { rules } if rules.len() == 1 => "1 rule".to_string(),
        Body::Rules { rules } => format!("{} rules", rules.len()),
        Body::Setting(TypedSetting::LibrariesAllowed { sources }) => {
            list("Libraries allowed", sources)
        }
        Body::Setting(TypedSetting::LibrariesBlocked { sources }) => {
            list("Libraries blocked", sources)
        }
        Body::Setting(TypedSetting::PluginsAllowed { installations }) => {
            list("Plugins allowed", installations)
        }
    }
}

fn images(n: usize) -> String {
    match n {
        1 => "1 image".to_string(),
        n => format!("{n} images"),
    }
}

/// Seconds as people read them.
fn duration(s: u32) -> String {
    match s {
        0 => "none".to_string(),
        s if s % 3600 == 0 => format!("{} h", s / 3600),
        s if s % 60 == 0 => format!("{} min", s / 60),
        s => format!("{s} s"),
    }
}
