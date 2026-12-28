//! What a library asks the org for (ADR 0099): the `permissions:` list of a
//! library file ([`LibraryPermissions`]), and what the compiler writes on a
//! Step of a library that has one ([`LibraryRequest`]). The rules that check
//! a list against the library's Steps are in `compile/permissions.rs`.

use super::credentials::IdentityRef;
use super::{is_false, StepSpec};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The prefix of the env names that tell a library Step which cloud identity
/// it got for an entry of its library's list ([`library_identity_env`]).
pub const LIBRARY_IDENTITY_ENV_PREFIX: &str = "SCARAB_LIBRARY_IDENTITY_";

/// The env name that holds the name of the cloud identity a library Step got
/// for the entry `entry` of its library's `cloud_identities`:
/// `SCARAB_LIBRARY_IDENTITY_<ENTRY>`, upper-cased with `-` as `_`. An entry's
/// name has no `_`, so two entries never share one. Not set when the Step
/// has no identity for the entry.
pub fn library_identity_env(entry: &str) -> String {
    format!(
        "{LIBRARY_IDENTITY_ENV_PREFIX}{}",
        entry.to_ascii_uppercase().replace('-', "_")
    )
}

/// The five things a library can ask for (ADR 0099 §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind {
    /// An entry of `cloud_identities`: the org chooses which identity.
    CloudIdentity,
    /// A secret, by its own name.
    Secret,
    /// The grant to run a Step in a `security.sandbox`.
    BuildSandbox,
    /// The grant to receive the registry credential.
    RegistryCredential,
    /// The grant to receive the forge credentials.
    ForgeCredentials,
}

impl PermissionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PermissionKind::CloudIdentity => "cloud_identity",
            PermissionKind::Secret => "secret",
            PermissionKind::BuildSandbox => "build_sandbox",
            PermissionKind::RegistryCredential => "registry_credential",
            PermissionKind::ForgeCredentials => "forge_credentials",
        }
    }
}

/// Which entry of a library's list: its kind, and its name for the two kinds
/// that have one. Reads as `secret:npm_token`, `cloud_identity:registry`,
/// `build_sandbox`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PermissionKey {
    pub kind: PermissionKind,
    pub name: Option<String>,
}

impl PermissionKey {
    pub fn named(kind: PermissionKind, name: &str) -> Self {
        Self {
            kind,
            name: Some(name.to_string()),
        }
    }

    pub fn grant(kind: PermissionKind) -> Self {
        Self { kind, name: None }
    }
}

impl std::fmt::Display for PermissionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.kind.as_str())?;
        match &self.name {
            Some(name) => write!(f, ":{name}"),
            None => Ok(()),
        }
    }
}

/// A named entry of a library's `permissions:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedPermission {
    pub name: String,
    /// Why the library needs it, in the library author's words.
    pub reason: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
}

/// An entry of a library's `permissions:` that is one of the trust grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantPermission {
    pub reason: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
}

/// A library file's `permissions:` (ADR 0099 §1): every permission its Steps
/// use, each with a reason. Only a library sets it, and a compiled Pipeline
/// never carries it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryPermissions {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cloud_identities: Vec<NamedPermission>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<NamedPermission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_sandbox: Option<GrantPermission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_credential: Option<GrantPermission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_credentials: Option<GrantPermission>,
}

impl LibraryPermissions {
    /// Every entry, with its reason and whether it is optional.
    pub(crate) fn entries(&self) -> Vec<(PermissionKey, &str, bool)> {
        let named = [
            (PermissionKind::CloudIdentity, &self.cloud_identities),
            (PermissionKind::Secret, &self.secrets),
        ];
        let grants = [
            (PermissionKind::BuildSandbox, &self.build_sandbox),
            (
                PermissionKind::RegistryCredential,
                &self.registry_credential,
            ),
            (PermissionKind::ForgeCredentials, &self.forge_credentials),
        ];
        let mut out = Vec::new();
        for (kind, entries) in named {
            out.extend(entries.iter().map(|e| {
                (
                    PermissionKey::named(kind, &e.name),
                    e.reason.as_str(),
                    e.optional,
                )
            }));
        }
        for (kind, entry) in grants {
            out.extend(
                entry
                    .iter()
                    .map(|e| (PermissionKey::grant(kind), e.reason.as_str(), e.optional)),
            );
        }
        out
    }
}

/// One entry of its library's list that a Step uses and Run creation decides
/// on: a cloud identity, a secret, the registry credential or the forge
/// credentials.
/// Written by the compiler on a Step of a library with `permissions:`; an
/// authored one is a compile error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryRequest {
    pub kind: PermissionKind,
    /// The entry's name in the library; `None` for a grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Why, in the library author's words.
    pub reason: String,
    /// The Step runs without it when it is not given; a required one refuses
    /// the Run.
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
    /// The cloud identity the org chose for the entry; `None` when it chose
    /// none, and for a grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// The target the Pipeline names for the entry where it invokes the
    /// library ([`StepSpec::targets`]). `None` when it names none, and always
    /// in a library that another library invokes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The `if` of the Step's entry, `${{ inputs.<name> }}`, until Run
    /// creation decides it
    /// ([`decide_library_identities`](crate::decide_library_identities)).
    #[serde(default, rename = "if", skip_serializing_if = "Option::is_none")]
    pub only_if: Option<String>,
    /// Whether the Step has it. Run creation sets `false` on an optional one
    /// that is missing.
    pub given: bool,
}

impl StepSpec {
    /// The names of the cloud identities this Step asks for.
    pub fn identity_names(&self) -> Vec<String> {
        self.identities.iter().map(|i| i.name.clone()).collect()
    }

    /// The target this Step names for each cloud identity it asks for, by the
    /// identity's name; none for an identity it names no target for.
    pub fn identity_targets(&self) -> BTreeMap<String, String> {
        self.identities
            .iter()
            .filter_map(|i| Some((i.name.clone(), i.target.clone()?)))
            .collect()
    }

    /// Whether this Step uses an entry of its library's `cloud_identities`,
    /// given or not.
    pub fn asks_library_identity(&self) -> bool {
        self.library_requests
            .iter()
            .any(|r| r.kind == PermissionKind::CloudIdentity)
    }

    /// Whether the secret `name` is one this Step's library lists as
    /// optional.
    pub(crate) fn secret_is_optional(&self, name: &str) -> bool {
        self.library_requests.iter().any(|r| {
            r.kind == PermissionKind::Secret && r.optional && r.name.as_deref() == Some(name)
        })
    }

    /// Mark the entry `key` of this Step's library as not given: the Step
    /// runs without it. A cloud identity leaves `identities` and its env
    /// name goes, and a secret leaves `secrets`; the forge credential is no
    /// longer asked for. A Step
    /// without the registry credential keeps `registry_auth`: it may still
    /// name a placement profile that carries a push role.
    pub fn run_without(&mut self, key: &PermissionKey) {
        for r in &mut self.library_requests {
            if r.kind == key.kind && r.name == key.name {
                r.given = false;
            }
        }
        match key.kind {
            PermissionKind::CloudIdentity => self.sync_library_identities(),
            PermissionKind::Secret => self.secrets.retain(|s| Some(&s.name) != key.name.as_ref()),
            PermissionKind::ForgeCredentials => self.forge_token = None,
            PermissionKind::RegistryCredential | PermissionKind::BuildSandbox => {}
        }
    }

    /// Set a library Step's `identities` and its `SCARAB_LIBRARY_IDENTITY_*`
    /// from the identities its requests give it: an identity two entries
    /// name with one target is asked for once. With two targets it is listed
    /// twice, and Run creation refuses the Step, naming both entries.
    pub(crate) fn sync_library_identities(&mut self) {
        self.env
            .retain(|(name, _)| !name.starts_with(LIBRARY_IDENTITY_ENV_PREFIX));
        let mut identities: Vec<IdentityRef> = Vec::new();
        for r in self
            .library_requests
            .iter()
            .filter(|r| r.kind == PermissionKind::CloudIdentity && r.given)
        {
            let (Some(entry), Some(identity)) = (&r.name, &r.identity) else {
                continue;
            };
            self.env
                .push((library_identity_env(entry), identity.clone()));
            let asked = IdentityRef {
                target: r.target.clone(),
                ..IdentityRef::named(identity)
            };
            if !identities.contains(&asked) {
                identities.push(asked);
            }
        }
        self.identities = identities;
    }
}
