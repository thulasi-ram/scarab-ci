//! [`InMemoryForgeGroups`]: forge teams and the copies of their members
//! without Postgres, for hermetic server tests.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use scarab_identity::{
    FailedRead, ForgeGroup, ForgeGroupMember, ForgeGroupStore, ForgeLogin, IdentityStore,
    MemberGroupError, MembersChange, MembersEvent, OrgSecurityEventLog, SecurityEvent, CLAIM_MS,
    COPY_FRESH_MS, READ_EVERY_MS,
};

use crate::{InMemoryEnvironmentGovernance, InMemoryIdentities};

/// An in-memory [`ForgeGroupStore`] over the governance store that names the
/// teams, the identities their members are matched to and the log their
/// events go to.
pub struct InMemoryForgeGroups {
    groups: Mutex<Vec<ForgeGroup>>,
    governance: Arc<InMemoryEnvironmentGovernance>,
    identities: Arc<InMemoryIdentities>,
    log: Arc<dyn OrgSecurityEventLog>,
    failing: AtomicBool,
}

impl InMemoryForgeGroups {
    pub fn new(
        governance: Arc<InMemoryEnvironmentGovernance>,
        identities: Arc<InMemoryIdentities>,
        log: Arc<dyn OrgSecurityEventLog>,
    ) -> Self {
        Self {
            groups: Mutex::default(),
            governance,
            identities,
            log,
            failing: AtomicBool::new(false),
        }
    }

    /// Fault injection: while `on`, every read fails, as an unreachable
    /// store's would.
    pub fn fail_reads(&self, on: bool) {
        self.failing.store(on, Ordering::SeqCst);
    }

    /// Put `group` in the store as it is, in place of one with its id.
    pub fn seed(&self, group: ForgeGroup) {
        let mut groups = self.groups.lock().unwrap();
        groups.retain(|g| g.id != group.id);
        groups.push(group);
    }

    /// Team `id` as stored, its members matched to nobody.
    pub fn stored(&self, id: &str) -> Option<ForgeGroup> {
        let groups = self.groups.lock().unwrap();
        groups.iter().find(|g| g.id == id).cloned()
    }

    async fn matched(
        &self,
        org: &str,
        only: Option<&[String]>,
        logins: &[ForgeLogin],
    ) -> Result<Vec<ForgeGroup>, MemberGroupError> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(MemberGroupError::Store("unreachable (injected)".into()));
        }
        let mut found: Vec<ForgeGroup> = {
            let groups = self.groups.lock().unwrap();
            let of_org = groups.iter().filter(|g| g.org == org);
            of_org
                .filter(|g| only.is_none_or(|ids| ids.contains(&g.id)))
                .cloned()
                .collect()
        };
        for g in &mut found {
            for m in &mut g.members {
                for l in logins.iter().filter(|l| l.forge_url == g.forge_url) {
                    if m.person.is_none() {
                        m.person = self.identities.pinned(&l.provider, &m.account_id).await?;
                    }
                }
            }
        }
        found.sort_by_key(|g| (g.path.to_lowercase(), g.id.clone()));
        Ok(found)
    }

    fn change<T>(&self, id: &str, change: impl FnOnce(&mut ForgeGroup) -> T) -> Option<T> {
        let mut groups = self.groups.lock().unwrap();
        groups.iter_mut().find(|g| g.id == id).map(change)
    }

    fn claim(&self, id: &str, now_ms: i64) -> Option<ForgeGroup> {
        self.change(id, |g| {
            (g.next_read_at <= now_ms).then(|| {
                g.tried_at = now_ms;
                g.next_read_at = now_ms + CLAIM_MS;
                g.clone()
            })
        })
        .flatten()
    }

    fn is_named(&self, group: &ForgeGroup) -> bool {
        self.governance
            .approver_lists(&group.org)
            .iter()
            .any(|(_, approvers)| approvers.contains(&group.id))
    }
}

#[async_trait]
impl ForgeGroupStore for InMemoryForgeGroups {
    async fn forge_groups(
        &self,
        org: &str,
        logins: &[ForgeLogin],
    ) -> Result<Vec<ForgeGroup>, MemberGroupError> {
        self.matched(org, None, logins).await
    }

    async fn forge_groups_by_id(
        &self,
        org: &str,
        ids: &[String],
        logins: &[ForgeLogin],
    ) -> Result<Vec<ForgeGroup>, MemberGroupError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.matched(org, Some(ids), logins).await
    }

    async fn add_forge_group(
        &self,
        group: &ForgeGroup,
        _confirmed: bool,
        event: &SecurityEvent,
    ) -> Result<String, MemberGroupError> {
        let key = |g: &ForgeGroup| (g.org.clone(), g.forge_url.clone(), g.account_id, g.team_id);
        {
            let mut groups = self.groups.lock().unwrap();
            if let Some(known) = groups.iter_mut().find(|g| key(g) == key(group)) {
                known.path = group.path.clone();
                return Ok(known.id.clone());
            }
        }
        self.log.append(event).await?;
        self.seed(group.clone());
        Ok(group.id.clone())
    }

    async fn claim_read(
        &self,
        id: &str,
        now_ms: i64,
    ) -> Result<Option<ForgeGroup>, MemberGroupError> {
        Ok(self.claim(id, now_ms))
    }

    async fn claim_due(&self, now_ms: i64) -> Result<Option<ForgeGroup>, MemberGroupError> {
        let due = {
            let groups = self.groups.lock().unwrap();
            groups
                .iter()
                .filter(|g| g.next_read_at <= now_ms && g.tried_at <= now_ms - READ_EVERY_MS)
                .filter(|g| self.is_named(g))
                .min_by_key(|g| (g.tried_at, g.id.clone()))
                .map(|g| g.id.clone())
        };
        Ok(due.and_then(|id| self.claim(&id, now_ms)))
    }

    async fn store_read(
        &self,
        id: &str,
        began_ms: i64,
        members: &[ForgeGroupMember],
        event: &MembersEvent<'_>,
    ) -> Result<bool, MemberGroupError> {
        let Some(before) = self.stored(id).filter(|g| g.read_at < began_ms) else {
            return Ok(false);
        };
        if let Some(change) = MembersChange::between(&before.members, members) {
            self.log.append(&event(&before, &change)).await?;
        }
        self.change(id, |g| {
            g.members = members.to_vec();
            g.members.sort_by(|a, b| a.account_id.cmp(&b.account_id));
            g.read_at = began_ms;
            g.next_read_at = g.next_read_at.max(began_ms + COPY_FRESH_MS);
            g.failed_at = None;
            g.read_error = None;
            g.unreadable = false;
        });
        Ok(true)
    }

    async fn store_failure(
        &self,
        claimed: &ForgeGroup,
        failure: &FailedRead,
    ) -> Result<(), MemberGroupError> {
        let mut groups = self.groups.lock().unwrap();
        for g in groups.iter_mut() {
            let same_account = g.org == claimed.org
                && g.forge_url == claimed.forge_url
                && g.account_id == claimed.account_id;
            if failure.whole_account && same_account {
                g.next_read_at = g.next_read_at.max(failure.next_read_at);
                g.unreadable = false;
            } else if !failure.whole_account && g.id == claimed.id && g.tried_at == claimed.tried_at
            {
                g.next_read_at = failure.next_read_at;
                g.unreadable = failure.unreadable;
            } else {
                continue;
            }
            g.failed_at = Some(failure.at);
            g.read_error = Some(failure.cause.clone());
        }
        Ok(())
    }
}
