//! Member groups: named sets of people an Environment's approvers may list
//! beside people (ADR-0098).
//!
//! A **Scarab group** belongs to one org, and its admins manage the members
//! here. A **forge group** is a team on the org's forge: Scarab keeps a copy
//! of its members and never changes the team. A group gives nobody a role.
//!
//! An approver entry is one string: a person's id, or a group's id. A group's
//! id starts with `~`, which no login handle can ([`base_handle`]), so a
//! person can never sign in under a name that reads as a group. An entry that
//! starts with `~` and names no known group is a group with no people in it:
//! nobody's approval meets it.
//!
//! [`base_handle`]: crate::base_handle

use std::collections::HashMap;

use async_trait::async_trait;

use crate::{IdentityError, SecurityEvent};

/// What an approver entry that names a group, and no person, starts with.
const GROUP_MARK: char = '~';

/// The most people one group may hold, Scarab's or a forge's.
pub const MAX_GROUP_MEMBERS: usize = 500;

/// The longest group name, in characters.
pub const MAX_GROUP_NAME_CHARS: usize = 64;

/// Where a group's members are managed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MemberGroupKind {
    /// In Scarab, by the org's admins.
    Scarab,
    /// On the forge, as a team.
    Forge,
}

impl MemberGroupKind {
    const ALL: [Self; 2] = [Self::Scarab, Self::Forge];

    fn prefix(self) -> &'static str {
        match self {
            Self::Scarab => "~g_",
            Self::Forge => "~t_",
        }
    }
}

/// A group's id: `~g_` (a Scarab group) or `~t_` (a forge group), then 32
/// lowercase hex characters. Random, and never shown as a name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MemberGroupId(String);

impl MemberGroupId {
    /// The id `s` is, or `None` for anything but the exact form.
    pub fn parse(s: &str) -> Option<Self> {
        let hex = MemberGroupKind::ALL
            .iter()
            .find_map(|k| s.strip_prefix(k.prefix()))?;
        (hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then(|| Self(s.to_string()))
    }

    /// An id from 16 random bytes. The randomness comes from the caller: a
    /// CSPRNG is I/O and stays out of this crate.
    pub fn from_random_bytes(kind: MemberGroupKind, bytes: [u8; 16]) -> Self {
        let mut id = kind.prefix().to_string();
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(id, "{b:02x}");
        }
        Self(id)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn kind(&self) -> MemberGroupKind {
        if self.0.starts_with(MemberGroupKind::Forge.prefix()) {
            MemberGroupKind::Forge
        } else {
            MemberGroupKind::Scarab
        }
    }
}

/// Whether approver entry `entry` names a group and no person, whether or not
/// the group exists or its id is well formed.
pub fn names_a_group(entry: &str) -> bool {
    entry.starts_with(GROUP_MARK)
}

/// What an approver written by name (in the Helm chart's values) stands for.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ApproverKind {
    /// A person, by login.
    Person,
    /// A Scarab group, by its name.
    Group,
    /// A team on the org's forge, by its path (`acme/platform`).
    ForgeGroup,
}

impl ApproverKind {
    const ALL: [Self; 3] = [Self::Person, Self::Group, Self::ForgeGroup];

    /// The wire and column name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Group => "group",
            Self::ForgeGroup => "forge_group",
        }
    }

    /// The kind a wire or column name names; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// The longest name an approver may be written by, in characters.
pub const MAX_APPROVER_NAME_CHARS: usize = 200;

/// An approver as someone wrote it down: a kind and a name, not yet the id
/// it stands for (ADR-0101 §4).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NamedApproverEntry {
    pub kind: ApproverKind,
    pub name: String,
}

impl NamedApproverEntry {
    /// The entry an approver list holds while nobody of that name is known:
    /// `~person:github:amy`, `~group:release-managers`. It starts as a
    /// group's id does and is never one, so every gate that needs it holds.
    pub fn waiting(&self) -> String {
        format!("{GROUP_MARK}{}:{}", self.kind.as_str(), self.name)
    }

    /// The approver a [`waiting`](Self::waiting) entry stands for; `None`
    /// for a person's id, a group's id, or any other text.
    pub fn parse_waiting(entry: &str) -> Option<Self> {
        let (kind, name) = entry.strip_prefix(GROUP_MARK)?.split_once(':')?;
        Some(Self {
            kind: ApproverKind::parse(kind)?,
            name: name.to_string(),
        })
    }
}

/// `typed` as a group's name: trimmed, 1 to [`MAX_GROUP_NAME_CHARS`]
/// characters, no control character, and no `:`, `~` or backtick, so it never
/// reads as a login or an id. The error says what to change.
pub fn group_name(typed: &str) -> Result<String, String> {
    let name = typed.trim();
    if name.is_empty() {
        return Err("a group needs a name".into());
    }
    if name.chars().count() > MAX_GROUP_NAME_CHARS {
        return Err(format!(
            "a group's name may have at most {MAX_GROUP_NAME_CHARS} characters"
        ));
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, ':' | '~' | '`'))
    {
        return Err("a group's name must not contain `:`, `~`, a backtick or a line break".into());
    }
    Ok(name.to_string())
}

/// One person in a Scarab group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupMember {
    /// The Principal's id.
    pub principal: String,
    /// Who added them, and when (unix ms).
    pub added_by: String,
    pub added_at: i64,
}

/// A Scarab group with its members, in the order they were added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberGroup {
    pub id: String,
    pub org: String,
    pub name: String,
    pub created_by: String,
    pub created_at: i64,
    pub members: Vec<GroupMember>,
}

/// An Environment, or a Project's overlay in it, whose approvers name a group.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct GroupUse {
    pub environment: String,
    /// The Project whose overlay names it; `None` for the baseline.
    pub project: Option<String>,
}

/// Why a [`MemberGroupStore`] write changed nothing.
#[derive(Debug, thiserror::Error)]
pub enum MemberGroupError {
    /// The org has no such group.
    #[error("no such group in this org")]
    NotFound,
    #[error("a group named `{0}` already exists in this org")]
    NameTaken(String),
    /// Environments still name it.
    #[error("the group is still an approver of {}", describe_uses(.0))]
    InUse(Vec<GroupUse>),
    #[error("a group may have at most {MAX_GROUP_MEMBERS} members")]
    TooManyMembers,
    /// Nobody here has this Principal id.
    #[error("`{0}` is not a Scarab user")]
    UnknownPerson(String),
    /// The Helm chart names an approver by this name, in these Environments:
    /// the write would let the group's members approve there, and nobody
    /// confirmed that (ADR-0101 §4).
    #[error(
        "the Helm chart names this group as an approver of {}: reload and confirm with a \
         passkey",
        .0.iter().map(|e| format!("environment `{e}`")).collect::<Vec<_>>().join(", ")
    )]
    ApproverWaits(Vec<String>),
    #[error("member group store: {0}")]
    Store(String),
}

impl From<IdentityError> for MemberGroupError {
    fn from(e: IdentityError) -> Self {
        Self::Store(e.to_string())
    }
}

/// `uses` as a refusal names them.
fn describe_uses(uses: &[GroupUse]) -> String {
    uses.iter()
        .map(|u| match &u.project {
            None => format!("environment `{}`", u.environment),
            Some(p) => format!("environment `{}` for project `{p}`", u.environment),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Scarab groups. Every write takes the org beside the group's id and finds
/// only that org's group, and commits its security event with the change.
#[async_trait]
pub trait MemberGroupStore: Send + Sync {
    /// `org`'s groups by name, each with its members.
    async fn groups(&self, org: &str) -> Result<Vec<MemberGroup>, MemberGroupError>;

    /// Those of `ids` that are groups of `org`, with their members. An id of
    /// another org, or of no group, is left out.
    async fn groups_by_id(
        &self,
        org: &str,
        ids: &[String],
    ) -> Result<Vec<MemberGroup>, MemberGroupError>;

    /// Create `group` (its members are ignored: a group starts empty). Where
    /// the Helm chart's approvers wait for a group of this name, it is that
    /// approver from now on.
    async fn create_group(
        &self,
        group: &MemberGroup,
        event: &SecurityEvent,
    ) -> Result<(), MemberGroupError>;

    /// Rename the group. When the Helm chart's approvers wait for the new
    /// name, its members approve there from now on: only with `confirmed`,
    /// else [`MemberGroupError::ApproverWaits`].
    async fn rename_group(
        &self,
        org: &str,
        id: &str,
        name: &str,
        confirmed: bool,
        event: &SecurityEvent,
    ) -> Result<(), MemberGroupError>;

    /// Delete the group and its members. [`MemberGroupError::InUse`] while an
    /// Environment's baseline or a Project's overlay names it. A governance
    /// write that names it at the same moment leaves an entry of a group that
    /// does not exist, which nobody's approval meets. The delete stands when
    /// the log does not take `event`.
    async fn delete_group(
        &self,
        org: &str,
        id: &str,
        event: &SecurityEvent,
    ) -> Result<(), MemberGroupError>;

    /// Add `principals`, all or none, with the one `event` that names them
    /// all. Someone already in the group is added again as of `now`, so a person who left the org and came back counts
    /// from then.
    async fn add_group_members(
        &self,
        org: &str,
        id: &str,
        principals: &[String],
        added_by: &str,
        now_ms: i64,
        event: &SecurityEvent,
    ) -> Result<(), MemberGroupError>;

    /// Remove `principal`; `Ok(false)` when they were not in it, which
    /// records nothing. The removal stands when the log does not take
    /// `event`.
    async fn remove_group_member(
        &self,
        org: &str,
        id: &str,
        principal: &str,
        event: &SecurityEvent,
    ) -> Result<bool, MemberGroupError>;

    /// The Environments of `org`, and the Projects' overlays in them, whose
    /// approvers name each group, by group id.
    async fn group_uses(
        &self,
        org: &str,
    ) -> Result<HashMap<String, Vec<GroupUse>>, MemberGroupError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{base_handle, ProviderIdentity};

    /// Only the exact form is an id, and no sign-in makes a handle that
    /// reads as one, bare or qualified.
    #[test]
    fn a_group_id_has_one_form_that_no_handle_can_take() {
        for kind in MemberGroupKind::ALL {
            let id = MemberGroupId::from_random_bytes(kind, [0xab; 16]);
            assert_eq!(MemberGroupId::parse(id.as_str()), Some(id.clone()));
            assert_eq!(id.kind(), kind);
            assert!(names_a_group(id.as_str()));

            let identity = ProviderIdentity {
                provider: "github".into(),
                external_id: "7".into(),
                handle: id.as_str().into(),
                email: None,
                email_verified: false,
                display_name: None,
            };
            for unqualified in [Some(id.as_str()), None] {
                let handle = base_handle(&identity, unqualified);
                assert!(!names_a_group(&handle), "{handle}");
            }
        }
        let hex = "ab".repeat(16);
        for not in [
            format!("~x_{hex}"),
            format!("~g_{}", hex.to_uppercase()),
            format!("~g_{hex}0"),
            format!(" ~g_{hex}"),
            format!("g_{hex}"),
            "~g_".into(),
            "~".into(),
            "p_0".into(),
        ] {
            assert_eq!(MemberGroupId::parse(&not), None, "{not}");
        }
        // Still a group, so never a person: an entry nobody meets.
        assert!(names_a_group("~future"));
    }

    /// An approver nobody is yet reads back as what was written, and never
    /// as a group's id or as a person, whatever its name is.
    #[test]
    fn a_waiting_approver_is_no_id() {
        let hex = "ab".repeat(16);
        for kind in ApproverKind::ALL {
            for name in ["github:amy", "a:b:c", &format!("g_{hex}"), &hex] {
                let written = NamedApproverEntry {
                    kind,
                    name: name.to_string(),
                };
                let entry = written.waiting();
                assert_eq!(MemberGroupId::parse(&entry), None, "{entry}");
                assert!(names_a_group(&entry), "{entry}");
                assert_eq!(NamedApproverEntry::parse_waiting(&entry), Some(written));
            }
        }
        for id in [format!("~g_{hex}"), format!("~t_{hex}"), "p_1".into()] {
            assert_eq!(NamedApproverEntry::parse_waiting(&id), None, "{id}");
        }
    }

    #[test]
    fn a_group_name_never_reads_as_a_login_or_an_id() {
        assert_eq!(
            group_name("  Release managers "),
            Ok("Release managers".into())
        );
        for bad in ["", "  ", "github:amy", "~g", "a`b", "a\nb"] {
            assert!(group_name(bad).is_err(), "{bad:?}");
        }
        assert!(group_name(&"é".repeat(64)).is_ok());
        assert!(group_name(&"é".repeat(65)).is_err());
    }

    /// Whoever deletes a group has to find every rule that names it: the
    /// refusal tells an Environment's own rule from a Project's overlay.
    #[test]
    fn a_group_in_use_is_refused_with_each_rule_that_names_it() {
        let in_use = MemberGroupError::InUse(vec![
            GroupUse {
                environment: "production".into(),
                project: None,
            },
            GroupUse {
                environment: "staging".into(),
                project: Some("web-api".into()),
            },
        ]);
        assert_eq!(
            in_use.to_string(),
            "the group is still an approver of environment `production`, \
             environment `staging` for project `web-api`"
        );
    }

    /// A failed read of people is a store failure, never "no such group".
    #[test]
    fn an_identity_store_failure_stays_a_store_failure() {
        let e = MemberGroupError::from(IdentityError::Issuance("connection refused".into()));
        assert!(matches!(&e, MemberGroupError::Store(m) if m.contains("connection refused")));
    }
}
