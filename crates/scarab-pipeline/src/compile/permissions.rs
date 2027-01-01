//! A library's permissions list (ADR 0099): reading it, or building it from
//! the Steps of a library that has none ([`asked_permissions`]), checking it
//! against the library's own Steps ([`check`]), comparing two versions
//! ([`permission_changes`]), and giving a library's Steps the cloud
//! identities the org chose ([`resolve_requests`]).
//!
//! Each library is read on its own: what an inner library asks for is on the
//! inner library's list.

use crate::cel::shown;
use crate::compile::library::{invoke_of, InvokeTarget};
use crate::compile::limits::{source_too_large, MAX_SOURCE_BYTES};
use crate::ir::PipelineIr;
use crate::params::{is_hidden_char, ParamType};
use crate::step::{
    is_cloud_identity_name, LibraryRequest, PermissionKey, PermissionKind, StepSpec,
    LIBRARY_IDENTITY_ENV_PREFIX, MAX_CLOUD_IDENTITY_NAME_CHARS, MAX_STEP_IDENTITIES,
};
use std::collections::{BTreeMap, BTreeSet};

/// The first Scarab version that reads `permissions:`. A library with a list
/// must require it: an older server cannot parse the file, and `requires:` is
/// what makes it say so by version.
const SINCE: semver::Version = semver::Version::new(0, 26, 0);

/// The first version that reads `optional: true` on a listed secret: an older
/// one refuses the file.
const SINCE_OPTIONAL_SECRET: semver::Version = semver::Version::new(0, 27, 0);

/// The longest `reason`, in characters.
const MAX_REASON_CHARS: usize = 200;

/// The most secrets one library may list.
const MAX_LISTED_SECRETS: usize = 32;

/// What a library asks the org for, as an admin reviews it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AskedPermissions {
    /// The library has a `permissions:` list. Without one the entries are
    /// built from its Steps, with no reasons.
    pub declared: bool,
    pub entries: Vec<AskedPermission>,
    /// The `lib:` names it invokes. Each has a list of its own.
    pub invokes: Vec<String>,
}

/// One entry, with the library's own Steps that use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskedPermission {
    pub key: PermissionKey,
    /// `None` in a list Scarab built.
    pub reason: Option<String>,
    pub optional: bool,
    /// By Step id.
    uses: BTreeMap<String, StepUse>,
}

/// What of a Step that uses an entry a new version may not change without a
/// person seeing it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StepUse {
    image: String,
    builds_dockerfile: bool,
    /// The `SCARAB_*` variables that read a value from outside, each with the
    /// text it is written as.
    outside: BTreeMap<String, String>,
    /// The library's input that decides whether the Step asks for it; `None`
    /// when it always asks.
    only_if: Option<String>,
    /// A secret the Step also has in an environment variable.
    secret_in_env: bool,
}

impl AskedPermission {
    /// The ids of the library's Steps that use it.
    pub fn steps(&self) -> Vec<&str> {
        self.uses.keys().map(String::as_str).collect()
    }

    /// Whether one of them builds a Dockerfile, whose commands are not the
    /// library's.
    pub fn builds_dockerfile(&self) -> bool {
        self.uses.values().any(|u| u.builds_dockerfile)
    }
}

/// What a version asks for beyond another one ([`permission_changes`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PermissionChanges {
    /// The entries that are new or changed, in the new version's order.
    pub entries: Vec<(PermissionKey, PermissionChange)>,
    /// The entries only the old version has.
    pub gone: Vec<PermissionKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionChange {
    New,
    /// Why, one sentence each.
    Changed(Vec<String>),
}

/// The permissions the library file `content` asks for. An error when the
/// file is not a library this build reads.
pub fn asked_permissions(content: &str) -> Result<AskedPermissions, String> {
    if content.len() > MAX_SOURCE_BYTES {
        return Err(source_too_large("the library", content.len()));
    }
    let lib: PipelineIr =
        scarab_yaml::from_str(content).map_err(|e| format!("the library failed to parse: {e}"))?;
    Ok(read(&lib))
}

/// What a Step uses, each as the entry that must cover it.
fn needs(step: &StepSpec) -> Vec<PermissionKey> {
    let mut out: Vec<PermissionKey> = Vec::new();
    out.extend(
        step.identities
            .iter()
            .map(|i| PermissionKey::named(PermissionKind::CloudIdentity, &i.name)),
    );
    out.extend(
        step.secrets
            .iter()
            .filter(|s| s.input.is_none())
            .map(|s| PermissionKey::named(PermissionKind::Secret, &s.name)),
    );
    for (kind, uses) in [
        (PermissionKind::BuildSandbox, step.sandbox().is_some()),
        (
            PermissionKind::RegistryCredential,
            step.registry_auth.asks(),
        ),
        (PermissionKind::ForgeCredentials, step.forge_token.is_some()),
    ] {
        if uses {
            out.push(PermissionKey::grant(kind));
        }
    }
    out
}

/// Whether the forge credentials reach `step` through its registry
/// credential: the one Scarab derives from the forge connection needs both
/// grants (ADR-0018).
fn forge_through_registry(step: &StepSpec) -> bool {
    step.registry_auth.asks() && step.forge_token.is_none()
}

/// How `step` uses the entry `key`.
fn step_use(step: &StepSpec, key: &PermissionKey) -> StepUse {
    let named = |name: &String| Some(name) == key.name.as_ref();
    let only_if = match key.kind {
        PermissionKind::CloudIdentity => step
            .identities
            .iter()
            .find(|i| named(&i.name))
            .and_then(|i| i.input_name()),
        PermissionKind::RegistryCredential => step.registry_auth.input_name(),
        PermissionKind::ForgeCredentials if forge_through_registry(step) => {
            step.registry_auth.input_name()
        }
        _ => None,
    };
    StepUse {
        image: step.image.clone(),
        builds_dockerfile: step.sandbox().is_some(),
        outside: step
            .env
            .iter()
            .filter(|(name, value)| name.starts_with("SCARAB_") && value.contains("${{"))
            .cloned()
            .collect(),
        only_if,
        secret_in_env: key.kind == PermissionKind::Secret
            && step
                .secrets
                .iter()
                .any(|s| s.env && s.input.is_none() && named(&s.name)),
    }
}

/// The Steps of `lib` that use each permission.
fn uses(lib: &PipelineIr) -> BTreeMap<PermissionKey, BTreeMap<String, StepUse>> {
    let mut out: BTreeMap<PermissionKey, BTreeMap<String, StepUse>> = BTreeMap::new();
    for step in &lib.steps {
        let mut keys = needs(step);
        if forge_through_registry(step) {
            keys.push(PermissionKey::grant(PermissionKind::ForgeCredentials));
        }
        for key in keys {
            let how = step_use(step, &key);
            out.entry(key).or_default().insert(step.id.clone(), how);
        }
    }
    out
}

fn read(lib: &PipelineIr) -> AskedPermissions {
    let mut uses = uses(lib);
    let entries = match &lib.permissions {
        Some(list) => list
            .entries()
            .into_iter()
            .map(|(key, reason, optional)| AskedPermission {
                reason: Some(reason.to_string()),
                optional,
                uses: uses.remove(&key).unwrap_or_default(),
                key,
            })
            .collect(),
        // What happens today without the grant decides which are optional:
        // a Step runs without a registry credential, and without the forge
        // credentials only when it asks for no `forge_token`.
        None => uses
            .into_iter()
            .map(|(key, uses)| AskedPermission {
                reason: None,
                optional: match key.kind {
                    PermissionKind::RegistryCredential => true,
                    PermissionKind::ForgeCredentials => {
                        !lib.steps.iter().any(|s| s.forge_token.is_some())
                    }
                    _ => false,
                },
                key,
                uses,
            })
            .collect(),
    };
    let mut invokes: Vec<String> = Vec::new();
    for step in &lib.steps {
        if let Some(Ok(InvokeTarget::Lib(name))) = invoke_of(step) {
            if !invokes.contains(&name) {
                invokes.push(name);
            }
        }
    }
    AskedPermissions {
        declared: lib.permissions.is_some(),
        entries,
        invokes,
    }
}

/// What is wrong with the permissions of `lib`, one line each: a Step that
/// uses something the list does not have, an entry no Step uses, a malformed
/// entry. Empty for a library with no list whose Steps ask for no cloud
/// identity. `installed`: not a file of the repository.
pub(crate) fn check(lib: &PipelineIr, installed: bool) -> Vec<String> {
    let mut out = target_problems(lib, installed);
    let Some(list) = &lib.permissions else {
        for step in lib.steps.iter().filter(|s| !s.identities.is_empty()) {
            out.push(format!(
                "step `{}`: `identities` in a library names entries of its \
                 `permissions.cloud_identities`, and this library has no `permissions:` list",
                step.id
            ));
        }
        return out;
    };
    if !lib
        .requires
        .as_ref()
        .is_some_and(|r| r.excludes_before(&SINCE))
    {
        out.push(format!(
            "`permissions:` needs Scarab {SINCE} or later; write `requires: {{ scarab: \
             \">={SINCE}\" }}`, so an older server refuses the library by its version"
        ));
    }
    if list.secrets.iter().any(|s| s.optional)
        && !lib
            .requires
            .as_ref()
            .is_some_and(|r| r.excludes_before(&SINCE_OPTIONAL_SECRET))
    {
        out.push(format!(
            "`permissions.secrets` with `optional: true` needs Scarab {SINCE_OPTIONAL_SECRET} or \
             later; write `requires: {{ scarab: \">={SINCE_OPTIONAL_SECRET}\" }}`"
        ));
    }
    for (what, len, max) in [
        (
            "cloud_identities",
            list.cloud_identities.len(),
            MAX_STEP_IDENTITIES,
        ),
        ("secrets", list.secrets.len(), MAX_LISTED_SECRETS),
    ] {
        if len > max {
            out.push(format!(
                "`permissions.{what}` lists {len} entries; the limit is {max}"
            ));
        }
    }
    let uses = uses(lib);
    let mut listed: BTreeSet<PermissionKey> = BTreeSet::new();
    for (key, reason, optional) in list.entries() {
        out.extend(entry_problems(&key, reason, optional));
        if !uses.contains_key(&key) {
            out.push(format!(
                "`permissions` lists `{}`, which no step of the library uses; remove it",
                shown(&key.to_string())
            ));
        }
        if key.kind == PermissionKind::ForgeCredentials
            && !optional
            && uses.contains_key(&key)
            && !lib.steps.iter().any(|s| s.forge_token.is_some())
        {
            out.push(
                "`permissions.forge_credentials` is used only through `registry_auth`, which \
                 has other credentials too; write `optional: true`"
                    .to_string(),
            );
        }
        if !listed.insert(key.clone()) {
            out.push(format!(
                "`permissions` lists `{}` more than once",
                shown(&key.to_string())
            ));
        }
    }
    for step in &lib.steps {
        for key in needs(step) {
            if !listed.contains(&key) {
                out.push(format!(
                    "step `{}` uses `{}`, which the library does not list; add it to \
                     `permissions:` with a `reason`",
                    step.id,
                    shown(&key.to_string())
                ));
            }
        }
        out.extend(identity_problems(step, lib));
    }
    out
}

/// A library that names a cloud identity target: the Pipeline does, where it
/// invokes the library (ADR 0105). It cannot for a file of the repository
/// ([`invoke_target_problems`]), so that message does not send its author there.
fn target_problems(lib: &PipelineIr, installed: bool) -> Vec<String> {
    let mut out = Vec::new();
    for step in &lib.steps {
        if !step.targets.is_empty() {
            out.push(format!(
                "step `{}`: `targets` can be written only in a Pipeline file; a library never \
                 names a cloud identity target",
                step.id
            ));
        }
        for i in step.identities.iter().filter(|i| i.target.is_some()) {
            let name = shown(&i.name);
            let instead = if installed {
                format!(
                    "; the Pipeline that invokes it does, with `targets: {{ {name}: <target> }}` \
                     on the invoke step"
                )
            } else {
                String::new()
            };
            out.push(format!(
                "step `{}`: `identities` entry `{name}` has a `target`, and a library never \
                 names one{instead}",
                step.id
            ));
        }
    }
    out
}

/// What is wrong with the `targets` of the invoke step `step`, whose target
/// `label` is the library `lib`: `installed`, or a file of the repository.
/// A name the library does not list would choose nothing, so it is refused.
pub(crate) fn invoke_target_problems(
    step: &StepSpec,
    label: &str,
    installed: bool,
    lib: &PipelineIr,
) -> Vec<String> {
    if step.targets.is_empty() {
        return Vec::new();
    }
    if !installed {
        return vec![format!(
            "step `{}`: `targets`: an org chooses cloud identities only for an installed library, \
             and `{label}` is a file of the repository",
            step.id
        )];
    }
    let entries: Vec<String> = lib
        .permissions
        .iter()
        .flat_map(|p| &p.cloud_identities)
        .map(|e| format!("`{}`", shown(&e.name)))
        .collect();
    if entries.is_empty() {
        return vec![format!(
            "step `{}`: `targets`: library `{label}` asks for no cloud identity",
            step.id
        )];
    }
    step.targets
        .keys()
        .map(|entry| format!("`{}`", shown(entry)))
        .filter(|entry| !entries.contains(entry))
        .map(|entry| {
            format!(
                "step `{}`: `targets` names {entry}, which library `{label}` does not list in \
                 `permissions.cloud_identities`; it lists {}",
                step.id,
                entries.join(", ")
            )
        })
        .collect()
}

/// Give `step`, one of the invoked library's own Steps, the targets the
/// invoke step names for its entries.
pub(crate) fn set_targets(targets: &BTreeMap<String, String>, step: &mut StepSpec) {
    if targets.is_empty() || !step.asks_library_identity() {
        return;
    }
    for r in step
        .library_requests
        .iter_mut()
        .filter(|r| r.kind == PermissionKind::CloudIdentity)
    {
        r.target = r
            .name
            .as_ref()
            .and_then(|entry| targets.get(entry))
            .cloned();
    }
    step.sync_library_identities();
}

fn entry_problems(key: &PermissionKey, reason: &str, optional: bool) -> Vec<String> {
    let mut out = Vec::new();
    let at = shown(&key.to_string());
    if reason.trim().is_empty()
        || reason.chars().count() > MAX_REASON_CHARS
        || reason.chars().any(is_hidden_char)
    {
        out.push(format!(
            "`permissions` entry `{at}` needs a `reason` of 1 to {MAX_REASON_CHARS} characters \
             of plain text on one line"
        ));
    }
    match (key.kind, &key.name) {
        (PermissionKind::CloudIdentity, Some(name)) if !is_cloud_identity_name(name) => {
            out.push(format!(
                "`permissions` entry `{at}`: a name in `cloud_identities` is \
                 1-{MAX_CLOUD_IDENTITY_NAME_CHARS} characters of `a-z`, `0-9` and `-`, starting \
                 with a letter or digit"
            ));
        }
        (PermissionKind::BuildSandbox, _) if optional => out.push(
            "`permissions.build_sandbox` says `optional: true`; a step written for the sandbox \
             does not work without it"
                .to_string(),
        ),
        _ => {}
    }
    out
}

/// What is wrong with how `step` takes its library's identities: an entry
/// used twice, an `if` that is not one of the library's `boolean` inputs, or
/// an env name Scarab sets.
fn identity_problems(step: &StepSpec, lib: &PipelineIr) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for i in &step.identities {
        let at = format!(
            "step `{}`: `identities` entry `{}`",
            step.id,
            shown(&i.name)
        );
        if !seen.insert(&i.name) {
            out.push(format!("{at} is listed more than once"));
        }
        let Some(text) = &i.only_if else { continue };
        let Some(input) = i.input_name() else {
            out.push(format!(
                "{at} has `if: {}`; `if` is exactly `${{{{ inputs.<name> }}}}` for one of the \
                 library's `boolean` inputs",
                shown(text)
            ));
            continue;
        };
        match lib.interface.inputs.iter().find(|p| p.name == input) {
            None => out.push(format!(
                "{at}: `if` reads `inputs.{input}`, which the library does not declare in \
                 `interface.inputs`"
            )),
            Some(p) if p.r#type != ParamType::Boolean => out.push(format!(
                "{at}: `if` reads `inputs.{input}`, which is not a `boolean`"
            )),
            Some(_) => {}
        }
    }
    for (name, _) in step
        .env
        .iter()
        .filter(|(n, _)| n.starts_with(LIBRARY_IDENTITY_ENV_PREFIX))
    {
        out.push(format!(
            "step `{}`: env `{}` is set by Scarab, to the cloud identity the step got for an \
             entry; a library may not set it",
            step.id,
            shown(name)
        ));
    }
    out
}

/// Write on `step`, one of `lib`'s own Steps, what Run creation decides of
/// its library's list, and replace the entry names in its `identities` with
/// the identities the org chose (`chosen`: entry to identity name). An entry
/// with no choice is removed and never looked up by its own name. Nothing for
/// a library with no list.
pub(crate) fn resolve_requests(
    lib: &PipelineIr,
    chosen: &BTreeMap<String, String>,
    step: &mut StepSpec,
) {
    let Some(list) = &lib.permissions else {
        return;
    };
    let keys = needs(step);
    let only_if: BTreeMap<&str, Option<&String>> = step
        .identities
        .iter()
        .map(|i| (i.name.as_str(), i.only_if.as_ref()))
        .collect();
    let mut requests = Vec::new();
    for (key, reason, optional) in list.entries() {
        // The sandbox is refused at Run creation for every library alike.
        if key.kind == PermissionKind::BuildSandbox || !keys.contains(&key) {
            continue;
        }
        let is_identity = key.kind == PermissionKind::CloudIdentity;
        let entry = key.name.as_deref().unwrap_or_default();
        let identity = is_identity.then(|| chosen.get(entry).cloned()).flatten();
        requests.push(LibraryRequest {
            kind: key.kind,
            reason: reason.to_string(),
            optional,
            given: !is_identity || identity.is_some(),
            identity,
            // The Pipeline's, set for each copy of the library it invokes.
            target: None,
            only_if: only_if.get(entry).copied().flatten().cloned(),
            name: key.name,
        });
    }
    step.library_requests = requests;
    step.sync_library_identities();
}

/// What `new` asks for that `old` did not, and what is gone. An entry
/// changed when another Step uses it, it became required, a Step that uses
/// it now builds a Dockerfile, runs another image, or reads a value from
/// outside in a `SCARAB_*` variable it did not have (ADR 0099 §3).
pub fn permission_changes(old: &AskedPermissions, new: &AskedPermissions) -> PermissionChanges {
    let mut out = PermissionChanges::default();
    for entry in &new.entries {
        let Some(before) = old.entries.iter().find(|e| e.key == entry.key) else {
            out.entries.push((entry.key.clone(), PermissionChange::New));
            continue;
        };
        let why = changed_because(before, entry);
        if !why.is_empty() {
            out.entries
                .push((entry.key.clone(), PermissionChange::Changed(why)));
        }
    }
    out.gone = old
        .entries
        .iter()
        .filter(|e| !new.entries.iter().any(|n| n.key == e.key))
        .map(|e| e.key.clone())
        .collect();
    out
}

fn changed_because(old: &AskedPermission, new: &AskedPermission) -> Vec<String> {
    let mut why = Vec::new();
    if old.optional && !new.optional {
        why.push("It is required now.".to_string());
    }
    for (step, now) in &new.uses {
        let Some(before) = old.uses.get(step) else {
            why.push(format!("The step {step} uses it now."));
            continue;
        };
        if now.builds_dockerfile && !before.builds_dockerfile {
            why.push(format!("The step {step} builds a Dockerfile now."));
        }
        if now.image != before.image {
            why.push(format!("The image of the step {step} is another one."));
        }
        if before.only_if.is_some() && now.only_if != before.only_if {
            why.push(match &now.only_if {
                None => format!("The step {step} always asks for it now."),
                Some(input) => {
                    format!("The step {step} asks for it when another input, {input}, is true.")
                }
            });
        }
        if now.secret_in_env && !before.secret_in_env {
            why.push(format!(
                "The step {step} has it in an environment variable now."
            ));
        }
        for (name, text) in &now.outside {
            match before.outside.get(name) {
                Some(was) if was == text => {}
                Some(_) => why.push(format!(
                    "The step {step} reads another value from outside in {name}."
                )),
                None => why.push(format!(
                    "The step {step} reads a value from outside in {name}."
                )),
            }
        }
    }
    why
}
