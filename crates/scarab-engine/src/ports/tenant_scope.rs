//! Whose Runs a cross-org list reads.

/// The tenants whose Runs a cross-org list reads: every one, or whole orgs
/// and single repositories (Projects). A caller's is the orgs and
/// repositories they may act in; a store filters by it in its query, so a
/// Run outside it never counts toward the query's limit.
///
/// A repository is kept by its name with ASCII case folded, and a Run's
/// project is folded the same way to compare, as a role on a Project
/// covers every spelling of its name (`Scope::is`); the org is compared as
/// written, as roles compare it (pre-release review 0.14.0 A2, B-5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantScope {
    every: bool,
    orgs: std::collections::BTreeSet<String>,
    projects: std::collections::BTreeSet<(String, String)>,
}

impl TenantScope {
    /// Every tenant.
    pub fn every() -> Self {
        Self {
            every: true,
            orgs: std::collections::BTreeSet::new(),
            projects: std::collections::BTreeSet::new(),
        }
    }

    /// No tenant.
    pub fn none() -> Self {
        Self {
            every: false,
            orgs: std::collections::BTreeSet::new(),
            projects: std::collections::BTreeSet::new(),
        }
    }

    /// The whole of `org`.
    pub fn org(org: &str) -> Self {
        let mut s = Self::none();
        s.add_org(org);
        s
    }

    /// The repository `org/project`.
    pub fn project(org: &str, project: &str) -> Self {
        let mut s = Self::none();
        s.add_project(org, project);
        s
    }

    /// Take in the whole of `org`.
    pub fn add_org(&mut self, org: &str) {
        self.projects.retain(|(o, _)| o != org);
        self.orgs.insert(org.to_string());
    }

    /// Take in the repository `org/project`, under any spelling of its name.
    pub fn add_project(&mut self, org: &str, project: &str) {
        if !self.every && !self.orgs.contains(org) {
            self.projects
                .insert((org.to_string(), project.to_ascii_lowercase()));
        }
    }

    /// Does it hold the Runs of `org/project`? The project's name is
    /// compared with ASCII case folded.
    pub fn holds(&self, org: &str, project: &str) -> bool {
        self.every
            || self.orgs.contains(org)
            || self
                .projects
                .contains(&(org.to_string(), project.to_ascii_lowercase()))
    }

    /// Does it hold the whole of `org`, and not only some of its
    /// repositories?
    pub fn holds_org(&self, org: &str) -> bool {
        self.every || self.orgs.contains(org)
    }

    /// Does it hold every tenant, the untenanted Runs (inline dev
    /// submissions) among them?
    pub fn holds_every(&self) -> bool {
        self.every
    }

    /// Does it hold no tenant at all?
    pub fn is_empty(&self) -> bool {
        !self.every && self.orgs.is_empty() && self.projects.is_empty()
    }

    /// The tenants both hold.
    pub fn intersect(&self, other: &Self) -> Self {
        if self.every {
            return other.clone();
        }
        if other.every {
            return self.clone();
        }
        let mut out = Self::none();
        for org in self.orgs.intersection(&other.orgs) {
            out.add_org(org);
        }
        for (a, b) in [(self, other), (other, self)] {
            for (org, project) in &a.projects {
                if b.holds(org, project) {
                    out.add_project(org, project);
                }
            }
        }
        out
    }

    /// The query parameters a SQL store binds it as: whether it holds
    /// every tenant, its whole orgs, and its repositories as two arrays of
    /// the same length (orgs, names). The names are ASCII lowercase: a store
    /// compares them to a Run's project folded the same way.
    pub fn as_arrays(&self) -> (bool, Vec<String>, Vec<String>, Vec<String>) {
        let orgs = self.orgs.iter().cloned().collect();
        let (p_orgs, p_names) = self.projects.iter().cloned().unzip();
        (self.every, orgs, p_orgs, p_names)
    }
}
