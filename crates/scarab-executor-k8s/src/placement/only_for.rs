//! Which Projects may use a placement profile (git-bug 9045415). A profile
//! with `only_for` takes the Steps of the Orgs and Projects it lists and of
//! no other; one without it takes every Step. [`is_open_to`] is the one place
//! that decides it: Run creation, the launch, the profile Scarab adds by
//! itself (`privileged_only.rs`) and the Run page all ask there.
//!
//! The names are the ones the forge gives the repository, compared as the
//! forge does, with ASCII case ignored. A Run keeps the names it was created
//! with. After a rename an entry matches no new Run until the operator edits
//! it: the profile closes, it never opens.

use super::PlacementConfig;
use scarab_engine::StepSpec;
use scarab_pipeline::PlacementProfile;

/// The Project whose Run a Step is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunProject<'a> {
    pub org: &'a str,
    pub project: &'a str,
}

impl<'a> RunProject<'a> {
    /// The Project the store filled in `spec`. `None` for a Run of no
    /// repository.
    pub(super) fn of(spec: &'a StepSpec) -> Option<Self> {
        Some(Self {
            org: spec.org.as_deref()?,
            project: spec.project.as_deref()?,
        })
    }
}

/// Whether a Step in a Run of `run` may have `profile`. `None`, a Run of no
/// repository or one whose Project is not known, gets no profile that has
/// `only_for`.
pub(super) fn is_open_to(profile: &PlacementProfile, run: Option<RunProject<'_>>) -> bool {
    let Some(only_for) = &profile.only_for else {
        return true;
    };
    let Some(run) = run else {
        return false;
    };
    let same_project = |entry: &String| {
        entry.split_once('/').is_some_and(|(org, project)| {
            org.eq_ignore_ascii_case(run.org) && project.eq_ignore_ascii_case(run.project)
        })
    };
    only_for
        .orgs
        .iter()
        .any(|org| org.eq_ignore_ascii_case(run.org))
        || only_for.projects.iter().any(same_project)
}

/// The refusal, at Run creation and at launch. A repository's author reads
/// it, so it does not say which Orgs and Projects the profile is open to.
pub(super) fn only_for_refusal(step: &str, name: &str) -> String {
    format!("step `{step}` names placement profile `{name}`, which is not open to this Project")
}

impl PlacementConfig {
    /// The refusal of the first profile `spec` names that is not open to its
    /// Project; `None` when all are. For a check before the launch asks for a
    /// credential; the launch itself refuses the same, and the profile Scarab
    /// adds too. A name the registry does not hold is refused elsewhere.
    pub fn closed_to_project_refusal(&self, step: &str, spec: &StepSpec) -> Option<String> {
        spec.placement_profiles
            .iter()
            .filter_map(|name| self.profile(name))
            .find(|p| !is_open_to(p, RunProject::of(spec)))
            .map(|p| only_for_refusal(step, &p.name))
    }

    /// The mistakes in an `only_for` the server refuses to start with, each
    /// of which would leave a profile open to more Runs than the operator
    /// meant, or to none. The chart refuses the same
    /// (`templates/configmap-placement.yaml`).
    pub(super) fn validate_only_for(&self) -> Result<(), String> {
        for p in &self.profiles {
            let Some(only_for) = &p.only_for else {
                continue;
            };
            let refused = |why: String| Err(format!("placement profile `{}` {why}", p.name));
            if p.default {
                return refused(
                    "sets both `default` and `only_for`; a step of any Project that names no \
                     profile would run on it"
                        .to_string(),
                );
            }
            // A Step names a profile and gets the first entry of that name.
            if self.profiles.iter().filter(|o| o.name == p.name).count() > 1 {
                return refused(
                    "sets `only_for` and another profile has the same name; list every Org and \
                     Project in one profile"
                        .to_string(),
                );
            }
            if only_for.orgs.is_empty() && only_for.projects.is_empty() {
                return refused(
                    "has an empty `only_for`; list `orgs` or `projects` under it, or remove the \
                     key to open the profile to every Project"
                        .to_string(),
                );
            }
            if let Some(org) = only_for.orgs.iter().find(|org| !is_forge_name(org)) {
                return refused(format!(
                    "lists `{org}` in `only_for.orgs`; write an Org's name, such as `acme`"
                ));
            }
            if let Some(entry) = only_for.projects.iter().find(|entry| !is_project(entry)) {
                return refused(format!(
                    "lists `{entry}` in `only_for.projects`; write a Project as `org/name`, such \
                     as `acme/web`, without `.git`. For every Project of an Org, list the Org in \
                     `only_for.orgs`"
                ));
            }
        }
        Ok(())
    }
}

/// Whether `name` is made of what a forge allows in the name of an Org or a
/// repository. A `*`, a space or a URL is not.
fn is_forge_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_project(entry: &str) -> bool {
    entry.split_once('/').is_some_and(|(org, name)| {
        is_forge_name(org) && is_forge_name(name) && !name.to_ascii_lowercase().ends_with(".git")
    })
}
