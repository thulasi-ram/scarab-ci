//! The check, at each launch and each refresh, that the org still gives a
//! library Step the cloud identities its Run was created with (ADR 0099 §7).
//! A choice taken back or changed since is never replaced by the new one:
//! the `run.create` Policies decided on the old name.

use std::collections::BTreeSet;

use scarab_engine::{
    Db, ExecError, LibraryIdentity, LibraryStep, StepRun, Withheld, WithheldCause as Cause,
};
use scarab_policy::library::LibraryStore;

use crate::exec::withheld;
use crate::govern::libraries::stored_step_version;

/// The entries of `library`'s identities whose choice is no longer the one
/// the Run was created with: the one kept for the repository of the library
/// version that wrote `step`. With no library store, or no version to be
/// found, none can be shown to stand, so all of them. A Step comes from one
/// version, so this is one read; none for a Step with no such identity.
///
/// A Run a server before 0.27.0 created has no version on its Steps. It is
/// read from the Run's stored Pipeline, never found by the source's name,
/// which another repository can have now.
pub(crate) async fn taken_back<'a>(
    libraries: Option<&dyn LibraryStore>,
    db: &dyn Db,
    step: &StepRun,
    library: &'a LibraryStep,
) -> Result<Vec<&'a LibraryIdentity>, ExecError> {
    let Some(first) = library.identities.first() else {
        return Ok(Vec::new());
    };
    let version = if first.version.is_empty() {
        stored_step_version(db, &step.run, &step.step.0)
            .await
            .map_err(ExecError::Other)?
    } else {
        Some(first.version.clone())
    };
    let chosen = match (libraries, version) {
        (Some(l), Some(version)) => {
            l.held_by_version(&first.org, &version)
                .await
                .map_err(|e| ExecError::Other(format!("library store: {e}")))?
                .cloud_identities
        }
        _ => Default::default(),
    };
    Ok(library
        .identities
        .iter()
        .filter(|i| chosen.get(&i.request) != Some(&i.identity))
        .collect())
}

/// The names of `library`'s identities that only entries of `taken_back`
/// gave the Step.
pub(crate) fn names_lost(
    library: &LibraryStep,
    taken_back: &[&LibraryIdentity],
) -> BTreeSet<String> {
    let kept: BTreeSet<&str> = library
        .identities
        .iter()
        .filter(|i| !taken_back.contains(i))
        .map(|i| i.identity.as_str())
        .collect();
    taken_back
        .iter()
        .map(|i| i.identity.as_str())
        .filter(|name| !kept.contains(name))
        .map(str::to_string)
        .collect()
}

/// Why a launch is refused for the required entry `lost`.
pub(crate) fn refusal(lost: &LibraryIdentity) -> String {
    format!(
        "{}, and the step's library requires it; start a new Run for the choice as it is now",
        moved(lost)
    )
}

/// What a Step that goes on without the identity of `lost` is told.
pub(crate) fn withheld(lost: &LibraryIdentity) -> Withheld {
    withheld::cloud_identity(
        Cause::PermissionRemoved,
        format!(
            "{}, so this step gets no credential for it; a new Run uses the choice as it is now",
            moved(lost)
        ),
    )
}

fn moved(lost: &LibraryIdentity) -> String {
    format!(
        "org `{}` took back or changed the cloud identity `{}` it had chosen for the entry `{}` \
         of the step's library since this Run was created",
        lost.org, lost.identity, lost.request
    )
}

/// Take from `env` the variable of each entry whose identity is not in
/// `admitted`: the variable says that the Step has it.
pub(crate) fn drop_env(
    env: &mut Vec<(String, String)>,
    library: &LibraryStep,
    taken_back: &[&LibraryIdentity],
    admitted: &BTreeSet<&str>,
) {
    for entry in library
        .identities
        .iter()
        .filter(|i| taken_back.contains(i) || !admitted.contains(i.identity.as_str()))
    {
        let variable = scarab_pipeline::library_identity_env(&entry.request);
        env.retain(|(name, _)| *name != variable);
    }
}
