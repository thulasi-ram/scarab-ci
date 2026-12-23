//! The check, at each launch and each refresh, that the org still gives a
//! library Step the cloud identities its Run was created with (ADR 0099 §7).
//! A choice taken back or changed since is never replaced by the new one:
//! the `run.create` Policies decided on the old name.

use std::collections::{BTreeMap, BTreeSet};

use scarab_engine::{ExecError, LibraryIdentity, LibraryStep, Withheld, WithheldCause as Cause};
use scarab_policy::library::LibraryStore;

use crate::exec::withheld;

/// The entries of `library`'s identities whose choice is no longer the one
/// the Run was created with. With no library store, none can be shown to
/// stand, so all of them. A Step comes from one library, so this is one read;
/// none for a Step with no such identity.
pub(crate) async fn taken_back<'a>(
    libraries: Option<&dyn LibraryStore>,
    library: &'a LibraryStep,
) -> Result<Vec<&'a LibraryIdentity>, ExecError> {
    let Some(first) = library.identities.first() else {
        return Ok(Vec::new());
    };
    let store = |e| ExecError::Other(format!("library store: {e}"));
    let chosen: BTreeMap<String, String> = match libraries {
        Some(l) if first.version.is_empty() => l
            .identity_choices(&first.org, &first.source)
            .await
            .map_err(store)?
            .into_iter()
            .map(|(request, c)| (request, c.identity))
            .collect(),
        Some(l) => {
            l.held_by_version(&first.org, &first.version)
                .await
                .map_err(store)?
                .cloud_identities
        }
        None => Default::default(),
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
