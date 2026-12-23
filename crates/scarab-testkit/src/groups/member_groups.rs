//! [`InMemoryMemberGroups`]: Scarab groups without Postgres, for hermetic
//! server tests.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use scarab_identity::{
    GroupMember, GroupUse, MemberGroup, MemberGroupError, MemberGroupStore, OrgSecurityEventLog,
    SecurityEvent, MAX_GROUP_MEMBERS,
};

use crate::InMemoryEnvironmentGovernance;

/// An in-memory [`MemberGroupStore`] over the governance store that names the
/// groups and the log their events go to. A change is made only after its
/// event is recorded.
pub struct InMemoryMemberGroups {
    groups: Mutex<Vec<MemberGroup>>,
    governance: Arc<InMemoryEnvironmentGovernance>,
    log: Arc<dyn OrgSecurityEventLog>,
    failing: AtomicBool,
    reads: AtomicUsize,
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

impl InMemoryMemberGroups {
    pub fn new(
        governance: Arc<InMemoryEnvironmentGovernance>,
        log: Arc<dyn OrgSecurityEventLog>,
    ) -> Self {
        Self {
            groups: Mutex::default(),
            governance,
            log,
            failing: AtomicBool::new(false),
            reads: AtomicUsize::new(0),
        }
    }

    /// Fault injection: while `on`, every read fails, as an unreachable
    /// store's would.
    pub fn fail_reads(&self, on: bool) {
        self.failing.store(on, Ordering::SeqCst);
    }

    /// How many times [`MemberGroupStore::groups_by_id`] was asked.
    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    /// `org`'s group `id` with `members`, as if an admin had made it at time
    /// zero.
    pub fn seed(&self, org: &str, id: &str, name: &str, members: &[&str]) {
        self.groups.lock().unwrap().push(MemberGroup {
            id: id.into(),
            org: org.into(),
            name: name.into(),
            created_by: "seed".into(),
            created_at: 0,
            members: members
                .iter()
                .map(|m| GroupMember {
                    principal: m.to_string(),
                    added_by: "seed".into(),
                    added_at: 0,
                })
                .collect(),
        });
    }

    fn reachable(&self) -> Result<(), MemberGroupError> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(MemberGroupError::Store("unreachable (injected)".into()));
        }
        Ok(())
    }

    /// `org`'s group `id`, or [`MemberGroupError::NotFound`].
    fn get(&self, org: &str, id: &str) -> Result<MemberGroup, MemberGroupError> {
        self.groups
            .lock()
            .unwrap()
            .iter()
            .find(|g| g.org == org && g.id == id)
            .cloned()
            .ok_or(MemberGroupError::NotFound)
    }

    fn free_name(&self, org: &str, name: &str, but: &str) -> Result<(), MemberGroupError> {
        let taken = self
            .groups
            .lock()
            .unwrap()
            .iter()
            .any(|g| g.org == org && g.id != but && same_name(&g.name, name));
        if taken {
            return Err(MemberGroupError::NameTaken(name.to_string()));
        }
        Ok(())
    }

    fn change(&self, id: &str, change: impl FnOnce(&mut MemberGroup)) {
        if let Some(g) = self.groups.lock().unwrap().iter_mut().find(|g| g.id == id) {
            change(g);
        }
    }
}

#[async_trait]
impl MemberGroupStore for InMemoryMemberGroups {
    async fn groups(&self, org: &str) -> Result<Vec<MemberGroup>, MemberGroupError> {
        self.reachable()?;
        let mut of_org: Vec<_> = self
            .groups
            .lock()
            .unwrap()
            .iter()
            .filter(|g| g.org == org)
            .cloned()
            .collect();
        of_org.sort_by_key(|g| (g.name.to_lowercase(), g.id.clone()));
        Ok(of_org)
    }

    async fn groups_by_id(
        &self,
        org: &str,
        ids: &[String],
    ) -> Result<Vec<MemberGroup>, MemberGroupError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.reachable()?;
        Ok(self
            .groups
            .lock()
            .unwrap()
            .iter()
            .filter(|g| g.org == org && ids.contains(&g.id))
            .cloned()
            .collect())
    }

    async fn create_group(
        &self,
        group: &MemberGroup,
        event: &SecurityEvent,
    ) -> Result<(), MemberGroupError> {
        self.free_name(&group.org, &group.name, "")?;
        self.log.append(event).await?;
        self.groups.lock().unwrap().push(MemberGroup {
            members: Vec::new(),
            ..group.clone()
        });
        Ok(())
    }

    async fn rename_group(
        &self,
        org: &str,
        id: &str,
        name: &str,
        _confirmed: bool,
        event: &SecurityEvent,
    ) -> Result<(), MemberGroupError> {
        self.get(org, id)?;
        self.free_name(org, name, id)?;
        self.log.append(event).await?;
        self.change(id, |g| g.name = name.to_string());
        Ok(())
    }

    async fn delete_group(
        &self,
        org: &str,
        id: &str,
        event: &SecurityEvent,
    ) -> Result<(), MemberGroupError> {
        self.get(org, id)?;
        if let Some(uses) = self.group_uses(org).await?.remove(id) {
            return Err(MemberGroupError::InUse(uses));
        }
        self.log.append(event).await?;
        self.groups.lock().unwrap().retain(|g| g.id != id);
        Ok(())
    }

    async fn add_group_members(
        &self,
        org: &str,
        id: &str,
        principals: &[String],
        added_by: &str,
        now_ms: i64,
        event: &SecurityEvent,
    ) -> Result<(), MemberGroupError> {
        let group = self.get(org, id)?;
        let mut people: BTreeSet<&str> =
            group.members.iter().map(|m| m.principal.as_str()).collect();
        people.extend(principals.iter().map(String::as_str));
        if people.len() > MAX_GROUP_MEMBERS {
            return Err(MemberGroupError::TooManyMembers);
        }
        self.log.append(event).await?;
        self.change(id, |g| {
            for p in principals.iter().collect::<BTreeSet<_>>() {
                g.members.retain(|m| m.principal != *p);
                g.members.push(GroupMember {
                    principal: p.clone(),
                    added_by: added_by.to_string(),
                    added_at: now_ms,
                });
            }
        });
        Ok(())
    }

    async fn remove_group_member(
        &self,
        org: &str,
        id: &str,
        principal: &str,
        event: &SecurityEvent,
    ) -> Result<bool, MemberGroupError> {
        let group = self.get(org, id)?;
        if !group.members.iter().any(|m| m.principal == principal) {
            return Ok(false);
        }
        self.log.append(event).await?;
        self.change(id, |g| g.members.retain(|m| m.principal != principal));
        Ok(true)
    }

    async fn group_uses(
        &self,
        org: &str,
    ) -> Result<HashMap<String, Vec<GroupUse>>, MemberGroupError> {
        let mut uses: HashMap<String, BTreeSet<GroupUse>> = HashMap::new();
        for (usage, approvers) in self.governance.approver_lists(org) {
            for a in approvers {
                if scarab_identity::names_a_group(&a) {
                    uses.entry(a).or_default().insert(usage.clone());
                }
            }
        }
        Ok(uses
            .into_iter()
            .map(|(id, uses)| (id, uses.into_iter().collect()))
            .collect())
    }
}
