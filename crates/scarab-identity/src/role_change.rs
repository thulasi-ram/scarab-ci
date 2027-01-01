//! A change to somebody's role, the rules it is decided by, and the role held
//! on all orgs.

use crate::{Action, Role, Scope};

/// One person's change to another's role, or to their own, as
/// [`RbacStore::change_role`](crate::RbacStore::change_role) writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleChange {
    pub subject: String,
    pub scope: Scope,
    /// The role to hold at `scope` from now on; `None` revokes.
    pub to: Option<Role>,
    pub by: RoleChanger,
    /// Unix ms, for the security events of what ends with the role.
    pub at: i64,
}

/// Whoever asks for a [`RoleChange`]: what the role they act with is made of,
/// besides their bindings, which the store reads as it writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleChanger {
    pub subject: String,
    /// The role they hold in every Org, as a configured owner does.
    pub global: Option<Role>,
    /// The most their credential allows: an API token's own role.
    pub ceiling: Option<Role>,
    /// The `caller` of the security events the change writes.
    pub caller: String,
}

impl RoleChanger {
    /// The role they act with where their bindings give them `bound`.
    pub fn acts_as(&self, bound: Option<Role>) -> Option<Role> {
        let live = self.global.max(bound);
        match self.ceiling {
            Some(ceiling) => live.map(|role| role.min(ceiling)),
            None => live,
        }
    }
}

/// What [`RbacStore::change_role`](crate::RbacStore::change_role) did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleChangeOutcome {
    Changed,
    /// Nothing written: whoever asks does not administer the scope (any
    /// more).
    NotAnAdmin,
    /// Nothing written: the role asked for is above `own`, the one whoever
    /// asks acts with.
    GrantsHigherRole {
        own: Role,
    },
    /// Nothing written: `subject` holds `held` at the scope, and it is above
    /// `own`, the one whoever asks acts with.
    HoldsHigherRole {
        own: Role,
        held: Role,
    },
    /// Nothing written: `subject` is the Org's only Owner, and the change
    /// would leave it none.
    LastOwner,
    /// Nothing written: whoever asks gives themselves a role, and administers
    /// the scope only through the role they hold on all orgs. A role of their
    /// own would outlive it.
    OwnRoleThroughAllOrgs,
}

/// The roles whoever asks for a [`RoleChange`] holds in its scope, the Org's
/// inherited, read under the lock the change is written under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChangersRoles {
    /// The highest one they hold now, one on all orgs included.
    pub live: Option<Role>,
    /// The highest one given in the scope itself.
    pub given: Option<Role>,
}

impl RoleChange {
    /// Whether the change may be made: `changers` are the roles whoever asks
    /// holds in the scope; `current` is the one `subject` holds at exactly this scope; and `another_owner`
    /// whether someone else is an Owner of the Org. All three must be read
    /// under the lock the write is made under.
    /// [`RoleChangeOutcome::Changed`] = write it.
    pub fn decide(
        &self,
        changers: ChangersRoles,
        current: Option<Role>,
        another_owner: bool,
    ) -> RoleChangeOutcome {
        let acts_as = self.by.acts_as(changers.live);
        let Some(own) = acts_as.filter(|role| role.allows(Action::Administer)) else {
            return RoleChangeOutcome::NotAnAdmin;
        };
        if self.to > Some(own) {
            return RoleChangeOutcome::GrantsHigherRole { own };
        }
        if let Some(held) = current.filter(|held| *held > own) {
            return RoleChangeOutcome::HoldsHigherRole { own, held };
        }
        let administers = |role: Option<Role>| role.is_some_and(|r| r.allows(Action::Administer));
        if self.to.is_some()
            && self.subject == self.by.subject
            && !administers(self.by.global.max(changers.given))
        {
            return RoleChangeOutcome::OwnRoleThroughAllOrgs;
        }
        let ends_an_owner = matches!(self.scope, Scope::Org(_))
            && current == Some(Role::Owner)
            && self.to != Some(Role::Owner);
        if ends_an_owner && !another_owner {
            return RoleChangeOutcome::LastOwner;
        }
        RoleChangeOutcome::Changed
    }
}

/// A role one person holds on all orgs (ADR-0111 §2): in every Org the server
/// knows, one created later included, and nowhere else. It is never Owner, and
/// it is no global role: what belongs to no Org stays with the install's owners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllOrgsRole {
    /// The person, by Principal id.
    pub subject: String,
    /// [`Role::Viewer`] or [`Role::Admin`] ([`AllOrgsRole::may_be`]).
    pub role: Role,
    /// Who gave it, by Principal id.
    pub granted_by: String,
    /// Unix ms.
    pub granted_at: i64,
}

impl AllOrgsRole {
    /// Whether `role` can be given on all orgs.
    pub fn may_be(role: Role) -> bool {
        matches!(role, Role::Viewer | Role::Admin)
    }
}
