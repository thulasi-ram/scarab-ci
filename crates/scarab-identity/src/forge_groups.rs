//! Forge groups: teams on an org's forge that an Environment's approvers may
//! name, each with Scarab's copy of who is in it (ADR-0098 §4).
//!
//! The forge decides who is in a team; Scarab reads it and never changes it.
//! The copy holds the forge's immutable account ids, and a person is whoever
//! signed in with that account through a login provider of the same forge.
//!
//! One read of a team runs at a time across all replicas. A replica takes the
//! turn with [`claim_read`](ForgeGroupStore::claim_read) or
//! [`claim_due`](ForgeGroupStore::claim_due), asks the forge, and records the
//! outcome. A replica that stops in between blocks the team for
//! [`CLAIM_MS`].

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{MemberGroupError, SecurityEvent};

/// How long an approval uses a copy without asking the forge, from when the
/// read that brought it began.
pub const COPY_FRESH_MS: i64 = 60 * 1000;

/// How long a read may take before another may start.
pub const CLAIM_MS: i64 = 15 * 1000;

/// How long after its last read a team some Environment names is read again
/// with nobody asking.
pub const READ_EVERY_MS: i64 = 15 * 60 * 1000;

/// The oldest copy a launch or a wait timer's release counts people from.
pub const COPY_MAX_AGE_MS: i64 = 60 * 60 * 1000;

/// A login provider on a forge: who signs in through `provider` is an account
/// of the forge at `forge_url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeLogin {
    pub provider: String,
    /// Without a trailing `/`.
    pub forge_url: String,
}

/// One account in a team.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeGroupMember {
    /// The forge's immutable account id.
    #[serde(rename = "id")]
    pub account_id: String,
    pub login: String,
    /// The id of the Principal the account signed in as; `None` for someone
    /// who never did. Looked up at each read of the store, not stored.
    #[serde(skip)]
    pub person: Option<String>,
}

/// A team with the copy of its members. Every time is unix ms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeGroup {
    pub id: String,
    pub org: String,
    /// The forge, without a trailing `/`, and its immutable ids of the
    /// account and the team.
    pub forge_url: String,
    pub account_id: u64,
    pub team_id: u64,
    /// `acme/platform`: shown only.
    pub path: String,
    pub members: Vec<ForgeGroupMember>,
    /// When the read that brought `members` began.
    pub read_at: i64,
    /// When a read last failed since then, and why. Both are cleared by a
    /// good read.
    pub failed_at: Option<i64>,
    pub read_error: Option<String>,
    /// The forge said the team is not there, or that Scarab may not read it.
    pub unreadable: bool,
    /// When the last read of any outcome began.
    pub tried_at: i64,
    /// No read begins before this.
    pub next_read_at: i64,
    pub created_by: String,
    pub created_at: i64,
}

impl ForgeGroup {
    /// Whether an approval may use the copy without asking the forge.
    pub fn is_fresh(&self, now_ms: i64) -> bool {
        now_ms - self.read_at < COPY_FRESH_MS
    }

    /// Whether some replica is reading the team.
    pub fn is_being_read(&self, now_ms: i64) -> bool {
        self.tried_at > self.read_at
            && self.failed_at.is_none_or(|at| self.tried_at > at)
            && self.next_read_at > now_ms
    }

    /// The ids of the people in the team who have signed in.
    pub fn people(&self) -> impl Iterator<Item = &str> {
        self.members.iter().filter_map(|m| m.person.as_deref())
    }
}

/// Who came into a team and who is gone from it between two reads, by login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembersChange {
    pub joined: Vec<String>,
    pub left: Vec<String>,
}

impl MembersChange {
    /// What changed from `old` to `new`, compared by account id; `None` when
    /// the same accounts are in both.
    pub fn between(old: &[ForgeGroupMember], new: &[ForgeGroupMember]) -> Option<Self> {
        let only_in = |a: &[ForgeGroupMember], b: &[ForgeGroupMember]| -> Vec<String> {
            a.iter()
                .filter(|m| !b.iter().any(|o| o.account_id == m.account_id))
                .map(|m| m.login.clone())
                .collect()
        };
        let change = Self {
            joined: only_in(new, old),
            left: only_in(old, new),
        };
        (!change.joined.is_empty() || !change.left.is_empty()).then_some(change)
    }
}

/// Makes the security event of a team, as it was stored, whose members
/// changed. Named here, not written in the trait: `async_trait` gives the
/// lifetimes elided in a method's signature names, and the callback would
/// then take only borrows as long as the call's.
pub type MembersEvent<'e> = dyn Fn(&ForgeGroup, &MembersChange) -> SecurityEvent + Send + Sync + 'e;

/// A read that brought no members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedRead {
    pub at: i64,
    /// Why, as a clause: "GitHub did not answer".
    pub cause: String,
    /// See [`ForgeGroup::unreadable`].
    pub unreadable: bool,
    /// No read of the team begins before this.
    pub next_read_at: i64,
    /// The forge refused the connection for its rate limit: the same holds
    /// for every team of that org on that forge account.
    pub whole_account: bool,
}

/// Forge groups and the copies of their members. `logins` say which login
/// provider's accounts are a forge's; a team of a forge with none has members
/// nobody is matched to.
#[async_trait]
pub trait ForgeGroupStore: Send + Sync {
    /// `org`'s teams by path.
    async fn forge_groups(
        &self,
        org: &str,
        logins: &[ForgeLogin],
    ) -> Result<Vec<ForgeGroup>, MemberGroupError>;

    /// Those of `ids` that are teams of `org`. An id of another org, or of no
    /// team, is left out.
    async fn forge_groups_by_id(
        &self,
        org: &str,
        ids: &[String],
        logins: &[ForgeLogin],
    ) -> Result<Vec<ForgeGroup>, MemberGroupError>;

    /// Keep `group`, just read, with `event`, and answer its id. A team the
    /// org already has keeps its id and its copy, takes the path, and records
    /// nothing. When the Helm chart's approvers wait for a team of this path,
    /// its members approve there from now on: only with `confirmed`, else
    /// [`MemberGroupError::ApproverWaits`].
    async fn add_forge_group(
        &self,
        group: &ForgeGroup,
        confirmed: bool,
        event: &SecurityEvent,
    ) -> Result<String, MemberGroupError>;

    /// Take the turn to read team `id`: its row as claimed, or `None` before
    /// its `next_read_at`. No other read of it begins for [`CLAIM_MS`].
    async fn claim_read(
        &self,
        id: &str,
        now_ms: i64,
    ) -> Result<Option<ForgeGroup>, MemberGroupError>;

    /// [`claim_read`](Self::claim_read) for the team unread longest, among
    /// those an Environment or an overlay of their org names and nobody read
    /// for [`READ_EVERY_MS`].
    async fn claim_due(&self, now_ms: i64) -> Result<Option<ForgeGroup>, MemberGroupError>;

    /// `members` are the team's as of a read that began at `began_ms`.
    /// `Ok(false)`, with nothing stored, when a read that began later is.
    /// When the accounts changed, `event` is recorded with them.
    async fn store_read(
        &self,
        id: &str,
        began_ms: i64,
        members: &[ForgeGroupMember],
        event: &MembersEvent<'_>,
    ) -> Result<bool, MemberGroupError>;

    /// The read of `claimed` failed: its members stay. Nothing is stored for
    /// a claim another read has replaced, except a rate limit.
    async fn store_failure(
        &self,
        claimed: &ForgeGroup,
        failure: &FailedRead,
    ) -> Result<(), MemberGroupError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(read_at: i64, tried_at: i64, failed_at: Option<i64>, next: i64) -> ForgeGroup {
        ForgeGroup {
            id: "~t_0".into(),
            org: "acme".into(),
            forge_url: "https://api.github.com".into(),
            account_id: 1,
            team_id: 2,
            path: "acme/platform".into(),
            members: Vec::new(),
            read_at,
            failed_at,
            read_error: failed_at.map(|_| "GitHub did not answer".into()),
            unreadable: false,
            tried_at,
            next_read_at: next,
            created_by: "p".into(),
            created_at: 0,
        }
    }

    #[test]
    fn a_read_is_under_way_from_its_claim_to_its_outcome_or_its_time_limit() {
        let read = group(100, 100, None, 100 + COPY_FRESH_MS);
        assert!(!read.is_being_read(200));
        let claimed = group(100, 70_000, None, 70_000 + CLAIM_MS);
        assert!(claimed.is_being_read(70_001));
        assert!(!claimed.is_being_read(70_000 + CLAIM_MS), "given up");
        let failed = group(100, 70_000, Some(71_000), 81_000);
        assert!(!failed.is_being_read(72_000));
        let again = group(100, 90_000, Some(71_000), 90_000 + CLAIM_MS);
        assert!(again.is_being_read(90_001));
    }

    /// By account id: a renamed login neither joined nor left.
    #[test]
    fn a_change_of_members_is_judged_by_account_id() {
        let m = |id: &str, login: &str| ForgeGroupMember {
            account_id: id.into(),
            login: login.into(),
            person: None,
        };
        let old = [m("1", "amy"), m("2", "bob")];
        assert_eq!(
            MembersChange::between(&old, &[m("2", "bobby"), m("1", "amy")]),
            None
        );
        assert_eq!(
            MembersChange::between(&old, &[m("1", "amy"), m("3", "bob")]),
            Some(MembersChange {
                joined: vec!["bob".into()],
                left: vec!["bob".into()],
            })
        );
    }
}
