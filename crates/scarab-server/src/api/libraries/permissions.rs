//! What a library asks the org for and what an install gives it (ADR 0099):
//! the list the review page and the library's page show, compared with the
//! installed version, and the check of what an install names.

use std::collections::{BTreeMap, BTreeSet};

use scarab_engine::DbError;
use scarab_pipeline::{
    asked_permissions, is_cloud_identity_name, permission_changes, AskedPermission,
    AskedPermissions, InstalledLibrary, PermissionChange, PermissionChanges, PermissionKey,
    PermissionKind,
};
use scarab_policy::library::{trust_match_key, InstallGives, LibraryStore, TrustGrant};
use serde::Serialize;
use utoipa::ToSchema;

use crate::base::error::ApiError;

/// What a library asks the org for.
#[derive(Debug, Serialize, ToSchema)]
pub struct LibraryPermissionsDto {
    /// The library file has a `permissions:` list. `false`: Scarab built
    /// this one from the file's Steps, with no reasons.
    pub declared: bool,
    pub entries: Vec<LibraryPermissionDto>,
    /// What the installed version asks for and this one does not. Empty
    /// when nothing is compared.
    pub gone: Vec<GonePermissionDto>,
    /// The installed libraries this one invokes, directly or through another,
    /// each with its own list. Its grants and identities are its source's.
    pub inner: Vec<InnerLibraryDto>,
    /// The other names this file is installed under in the org, at any
    /// commit. They receive the same grants and cloud identities.
    pub also_installed_as: Vec<String>,
}

/// What an entry is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKindDto {
    CloudIdentity,
    Secret,
    BuildSandbox,
    RegistryCredential,
    ForgeCredentials,
}

impl From<PermissionKind> for PermissionKindDto {
    fn from(k: PermissionKind) -> Self {
        match k {
            PermissionKind::CloudIdentity => PermissionKindDto::CloudIdentity,
            PermissionKind::Secret => PermissionKindDto::Secret,
            PermissionKind::BuildSandbox => PermissionKindDto::BuildSandbox,
            PermissionKind::RegistryCredential => PermissionKindDto::RegistryCredential,
            PermissionKind::ForgeCredentials => PermissionKindDto::ForgeCredentials,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PermissionChangeDto {
    New,
    Changed,
}

/// One entry of a library's list.
#[derive(Debug, Serialize, ToSchema)]
pub struct LibraryPermissionDto {
    /// What an install writes in `accept` for it: `secret:npm_token`,
    /// `cloud_identity:registry`, `build_sandbox`.
    pub key: String,
    pub kind: PermissionKindDto,
    /// The secret's name, or the entry's name in the library for a cloud
    /// identity. `null` for a grant.
    pub name: Option<String>,
    /// Why, in the library author's words; `null` in a list Scarab built.
    pub reason: Option<String>,
    /// The library works without it.
    pub optional: bool,
    /// The library's Steps that use it.
    pub steps: Vec<String>,
    /// One of them builds a Dockerfile, whose commands are not the library's.
    pub builds_dockerfile: bool,
    /// The install must name it in `accept`: it is new, or changed since the
    /// installed version. `null` when it needs no acceptance.
    pub change: Option<PermissionChangeDto>,
    /// Why it changed, one sentence each.
    pub changed_because: Vec<String>,
    /// The source holds the grant, or the org chose a cloud identity for the
    /// entry. Always `false` for a secret, which nobody gives.
    pub held: bool,
    /// The name of the cloud identity the org chose for the entry.
    pub identity: Option<String>,
}

/// An entry only the installed version has.
#[derive(Debug, Serialize, ToSchema)]
pub struct GonePermissionDto {
    pub key: String,
    pub kind: PermissionKindDto,
    pub name: Option<String>,
    /// The source keeps the grant or the choice after the install.
    pub held: bool,
}

/// A library another one invokes.
#[derive(Debug, Serialize, ToSchema)]
pub struct InnerLibraryDto {
    /// The library name, as `invoke: lib:<name>` writes it.
    pub library: String,
    pub installed: bool,
    pub declared: bool,
    pub entries: Vec<LibraryPermissionDto>,
}

/// What a version is compared with.
pub(crate) enum ComparedWith {
    /// Nothing: the library's own page.
    Nothing,
    /// The version is not installed under this name yet.
    FirstInstall,
    /// The installed version's content.
    Installed(String),
}

/// What the org gives a source.
#[derive(Default)]
struct Held {
    grants: BTreeSet<TrustGrant>,
    /// Entry name to identity name.
    identities: BTreeMap<String, String>,
}

impl Held {
    fn holds(&self, key: &PermissionKey) -> bool {
        match (grant_of(key.kind), &key.name) {
            (Some(grant), _) => self.grants.contains(&grant),
            (None, Some(name)) if key.kind == PermissionKind::CloudIdentity => {
                self.identities.contains_key(name)
            }
            _ => false,
        }
    }
}

/// The trust grant an entry of `kind` is, if it is one.
pub(crate) fn grant_of(kind: PermissionKind) -> Option<TrustGrant> {
    match kind {
        PermissionKind::BuildSandbox => Some(TrustGrant::BuildSandbox),
        PermissionKind::RegistryCredential => Some(TrustGrant::RegistryCredential),
        PermissionKind::ForgeCredentials => Some(TrustGrant::ForgeCredentials),
        PermissionKind::CloudIdentity | PermissionKind::Secret => None,
    }
}

/// The entries of `new` an install must accept. On an upgrade, what is new
/// or changed, whether or not the version has a list. On a first install
/// every entry of a file with a list, and none of a file without one.
fn to_accept(compared: &ComparedWith, new: &AskedPermissions) -> PermissionChanges {
    match compared {
        ComparedWith::Nothing => PermissionChanges::default(),
        ComparedWith::FirstInstall if !new.declared => PermissionChanges::default(),
        ComparedWith::FirstInstall => permission_changes(&AskedPermissions::default(), new),
        // A stored version this server no longer reads asked for nothing it
        // can tell, so everything is new.
        ComparedWith::Installed(old) => {
            permission_changes(&asked_permissions(old).unwrap_or_default(), new)
        }
    }
}

/// The permissions of the library file `content` from `source`, as `org`
/// sees it under `name`.
pub(crate) async fn describe(
    store: &dyn LibraryStore,
    org: &str,
    name: &str,
    source: &str,
    content: String,
    compared: ComparedWith,
) -> Result<LibraryPermissionsDto, ApiError> {
    let key = trust_match_key(source);
    let trusted = store.trusted_sources(org).await?;
    let installed = store.installed_for_compile(org).await?;
    let own = Held {
        grants: grants_of(&trusted, source),
        identities: store
            .identity_choices(org, source)
            .await?
            .into_iter()
            .map(|(request, c)| (request, c.identity))
            .collect(),
    };
    let also_installed_as = installed
        .iter()
        .filter(|(other, l)| other.as_str() != name && trust_match_key(&l.source) == key)
        .map(|(other, _)| other.clone())
        .collect();
    let name = name.to_string();
    // Reading the files is work, not waiting.
    tokio::task::spawn_blocking(move || {
        let asked = asked_permissions(&content).map_err(ApiError::BadRequest)?;
        let changes = to_accept(&compared, &asked);
        let gone = changes
            .gone
            .iter()
            .map(|k| GonePermissionDto {
                key: k.to_string(),
                kind: k.kind.into(),
                name: k.name.clone(),
                held: own.holds(k),
            })
            .collect();
        Ok(LibraryPermissionsDto {
            declared: asked.declared,
            inner: inner_libraries(&name, &asked, &installed, &trusted),
            entries: entries(&asked, &changes, &own),
            gone,
            also_installed_as,
        })
    })
    .await
    .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?
}

fn grants_of(
    trusted: &[scarab_policy::library::TrustedSource],
    source: &str,
) -> BTreeSet<TrustGrant> {
    let key = trust_match_key(source);
    trusted
        .iter()
        .filter(|t| trust_match_key(&t.source) == key)
        .map(|t| t.grant)
        .collect()
}

fn entries(
    asked: &AskedPermissions,
    changes: &PermissionChanges,
    held: &Held,
) -> Vec<LibraryPermissionDto> {
    asked
        .entries
        .iter()
        .map(|e: &AskedPermission| {
            let change = changes
                .entries
                .iter()
                .find(|(k, _)| *k == e.key)
                .map(|(_, c)| c);
            LibraryPermissionDto {
                key: e.key.to_string(),
                kind: e.key.kind.into(),
                name: e.key.name.clone(),
                reason: e.reason.clone(),
                optional: e.optional,
                steps: e.steps().into_iter().map(str::to_string).collect(),
                builds_dockerfile: e.builds_dockerfile(),
                change: change.map(|c| match c {
                    PermissionChange::New => PermissionChangeDto::New,
                    PermissionChange::Changed(_) => PermissionChangeDto::Changed,
                }),
                changed_because: match change {
                    Some(PermissionChange::Changed(why)) => why.clone(),
                    _ => Vec::new(),
                },
                held: held.holds(&e.key),
                identity: match (e.key.kind, &e.key.name) {
                    (PermissionKind::CloudIdentity, Some(name)) => {
                        held.identities.get(name).cloned()
                    }
                    _ => None,
                },
            }
        })
        .collect()
}

/// The libraries `asked` invokes, each once, in the order they are reached.
fn inner_libraries(
    name: &str,
    asked: &AskedPermissions,
    installed: &BTreeMap<String, InstalledLibrary>,
    trusted: &[scarab_policy::library::TrustedSource],
) -> Vec<InnerLibraryDto> {
    let mut out: Vec<InnerLibraryDto> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::from([name.to_string()]);
    let mut next: Vec<String> = asked.invokes.iter().rev().cloned().collect();
    while let Some(library) = next.pop() {
        if !seen.insert(library.clone()) {
            continue;
        }
        let read = installed
            .get(&library)
            .map(|l| (l, asked_permissions(&l.content).unwrap_or_default()));
        out.push(match read {
            Some((l, asked)) => {
                next.extend(asked.invokes.iter().rev().cloned());
                let held = Held {
                    grants: grants_of(trusted, &l.source),
                    identities: l.cloud_identities.clone(),
                };
                InnerLibraryDto {
                    library,
                    installed: true,
                    declared: asked.declared,
                    entries: entries(&asked, &PermissionChanges::default(), &held),
                }
            }
            None => InnerLibraryDto {
                library,
                installed: false,
                declared: false,
                entries: Vec::new(),
            },
        });
    }
    out
}

/// What an install names, beyond the grants it carries.
pub(crate) struct InstallNames {
    /// The grants it adds.
    pub allow: BTreeSet<TrustGrant>,
    /// Entry name to identity name, `None` for none.
    pub cloud_identities: BTreeMap<String, Option<String>>,
    /// Entry name to the identity the review showed as chosen.
    pub shown_cloud_identities: BTreeMap<String, String>,
    /// The keys of the entries it accepts.
    pub accept: BTreeSet<String>,
}

/// What the install of the library file `content` gives, or why it is
/// refused: 400 for an entry it leaves out or that the version does not
/// have, 409 for a grant the source got since the review. `held` is what the
/// source holds, which the install named in `carry_grants`.
///
/// Only the two contents, which the install names by hash, and `held`, which
/// the store reads again under its lock, decide it.
pub(crate) fn check_install(
    content: &str,
    compared: &ComparedWith,
    held: &BTreeSet<TrustGrant>,
    names: InstallNames,
) -> Result<InstallGives, ApiError> {
    let asked = asked_permissions(content).map_err(ApiError::BadRequest)?;
    let bad = |why: String| Err(ApiError::BadRequest(why));
    let grant_name = |g: TrustGrant| g.as_str();

    let missing: Vec<String> = to_accept(compared, &asked)
        .entries
        .into_iter()
        .filter(|(key, _)| !names.accept.contains(&key.to_string()))
        .map(|(key, change)| match change {
            PermissionChange::New => format!("`{key}` is new"),
            PermissionChange::Changed(why) => format!("`{key}` changed: {}", why.join(" ")),
        })
        .collect();
    if !missing.is_empty() {
        let keys: Vec<&str> = missing.iter().filter_map(|m| m.split('`').nth(1)).collect();
        return bad(format!(
            "this version asks for permissions the install does not accept: {}. Review them \
             and name each in `accept`: [\"{}\"]",
            missing.join("; "),
            keys.join("\", \"")
        ));
    }
    let known: BTreeSet<String> = asked.entries.iter().map(|e| e.key.to_string()).collect();
    if let Some(key) = names.accept.iter().find(|k| !known.contains(*k)) {
        return bad(format!(
            "`accept` names `{}`, which this version does not ask for",
            key.escape_debug()
        ));
    }

    let declared = |kind: PermissionKind| {
        asked
            .entries
            .iter()
            .filter(move |e| asked.declared && e.key.kind == kind)
    };
    for &grant in &names.allow {
        if held.contains(&grant) {
            return Err(ApiError::Conflict(format!(
                "the source holds `{}` already; fetch again and name it in `carry_grants`",
                grant_name(grant)
            )));
        }
        let listed = asked
            .entries
            .iter()
            .any(|e| asked.declared && grant_of(e.key.kind) == Some(grant));
        if !listed {
            return bad(format!(
                "`allow` names `{}`, which the library's `permissions:` list does not ask for; \
                 trust the source with it on its own if it needs it",
                grant_name(grant)
            ));
        }
    }
    for e in asked
        .entries
        .iter()
        .filter(|e| asked.declared && !e.optional)
    {
        let Some(grant) = grant_of(e.key.kind) else {
            continue;
        };
        if !held.contains(&grant) && !names.allow.contains(&grant) {
            return bad(format!(
                "the library requires `{}`, and the source does not hold it; name it in `allow`",
                grant_name(grant)
            ));
        }
    }

    let requests: BTreeSet<&str> = declared(PermissionKind::CloudIdentity)
        .filter_map(|e| e.key.name.as_deref())
        .collect();
    if let Some(entry) = requests
        .iter()
        .find(|r| !names.cloud_identities.contains_key(**r))
    {
        return bad(format!(
            "`cloud_identities` leaves out `{entry}`; name the identity it gets, or `null` for \
             none"
        ));
    }
    for (entry, identity) in &names.cloud_identities {
        if !requests.contains(entry.as_str()) {
            return bad(format!(
                "`cloud_identities` names `{}`, which this version does not ask for",
                entry.escape_debug()
            ));
        }
        if let Some(identity) = identity {
            check_identity_name(identity)?;
        }
    }
    Ok(InstallGives {
        allow: names.allow,
        cloud_identities: names.cloud_identities,
        shown_cloud_identities: names.shown_cloud_identities,
    })
}

pub(crate) fn check_identity_name(name: &str) -> Result<(), ApiError> {
    if is_cloud_identity_name(name) {
        return Ok(());
    }
    Err(ApiError::BadRequest(format!(
        "`{}` is not a cloud identity name: 1-63 characters of `a-z`, `0-9` and `-`, starting \
         with a letter or digit",
        name.escape_debug()
    )))
}

/// Whether a library installed in `org` from `source` lists the cloud
/// identity entry `request`. A choice for an entry nobody asks for would be
/// taken by a later version that does.
pub(crate) async fn is_requested(
    store: &dyn LibraryStore,
    org: &str,
    source: &str,
    request: &str,
) -> Result<bool, ApiError> {
    let key = trust_match_key(source);
    let wanted = PermissionKey::named(PermissionKind::CloudIdentity, request);
    Ok(store
        .installed_for_compile(org)
        .await?
        .values()
        .filter(|l| trust_match_key(&l.source) == key)
        .filter_map(|l| asked_permissions(&l.content).ok())
        .any(|asked| asked.declared && asked.entries.iter().any(|e| e.key == wanted)))
}
