//! The people an org knows: everyone who holds a role in it (org,
//! repository or all orgs), everyone the forge listed as a member of an account one of
//! its connections serves, and everyone who signed in and opened it in the
//! last 90 days. The Members list, the list of people with no role and the
//! Grant role search read this one set, so an admin of one org never sees
//! someone known only to another org on the same server.
//!
//! Each entry point takes the org as [`canonical_org_of`] names it, so all
//! three read the same org's records whatever case the URL uses.
//!
//! [`canonical_org_of`]: crate::base::orgs::canonical_org_of

use std::collections::{BTreeMap, HashSet};

use scarab_identity::{AllOrgsRole, Binding, ForgeOrgMembership, OrgVisit};

use crate::base::error::ApiError;
use crate::base::people::{People, PersonDto};
use crate::state::AppState;

/// One read of who an org knows, by Principal. One query per source.
pub(crate) struct OrgPeople {
    bindings: Vec<Binding>,
    /// The roles on all orgs, this one among them.
    on_all_orgs: Vec<AllOrgsRole>,
    memberships: Vec<ForgeOrgMembership>,
    /// Empty when read for [`OrgPeople::members`], which does not need them.
    visits: Vec<OrgVisit>,
    /// The Principals the records name: a binding may be stored under a
    /// handle (history from before ADR-0080).
    people: People,
}

/// A person on the org's Members list.
pub(crate) struct MemberRow {
    pub(crate) person: PersonDto,
    /// `false` = created by a forge import, not signed into yet; `None` =
    /// no identity store knows them.
    pub(crate) claimed: Option<bool>,
    pub(crate) org_role: Option<String>,
    /// The role they hold on all orgs.
    pub(crate) all_orgs_role: Option<String>,
    /// By name, sorted.
    pub(crate) repositories: Vec<String>,
    /// They hold an org or repository role.
    pub(crate) bound: bool,
    /// The forge listed them as a member.
    pub(crate) forge_listed: bool,
    /// When the forge last said so, the latest across providers.
    pub(crate) seen_at: Option<i64>,
}

/// A person who opened the org and holds no role in it, and whom the forge
/// does not list as a member.
pub(crate) struct Visitor {
    pub(crate) person: PersonDto,
    pub(crate) first_seen_at: i64,
    pub(crate) last_seen_at: i64,
}

impl OrgPeople {
    /// Everyone `org` knows: roles, forge members and visits. A store that
    /// is not wired contributes nobody.
    pub(crate) async fn everyone(st: &AppState, org: &str) -> Result<OrgPeople, ApiError> {
        Self::read(st, org, true).await
    }

    /// The org's members: roles and forge members, no visits.
    pub(crate) async fn members(st: &AppState, org: &str) -> Result<OrgPeople, ApiError> {
        Self::read(st, org, false).await
    }

    async fn read(st: &AppState, org: &str, visits: bool) -> Result<OrgPeople, ApiError> {
        let store_err = |e: scarab_identity::IdentityError| ApiError::from(e);
        let bindings = match st.rbac.as_ref() {
            Some(rbac) => rbac
                .bindings(org)
                .await
                .map_err(store_err)?
                .into_iter()
                .map(|(b, _)| b)
                .collect(),
            None => Vec::new(),
        };
        let on_all_orgs = match st.rbac.as_ref() {
            Some(rbac) => rbac.all_orgs_roles().await.map_err(store_err)?,
            None => Vec::new(),
        };
        let (memberships, visits) = match st.identities.as_ref() {
            Some(store) => {
                let memberships = store.forge_org_memberships(org).await.map_err(store_err)?;
                let visits = if visits {
                    let since = st.clock.now().await.0 - scarab_identity::ORG_VISIT_RETENTION_MS;
                    store.org_visits(org, since).await.map_err(store_err)?
                } else {
                    Vec::new()
                };
                (memberships, visits)
            }
            None => (Vec::new(), Vec::new()),
        };
        let people = st
            .people(
                bindings
                    .iter()
                    .map(|b| b.subject.as_str())
                    .chain(on_all_orgs.iter().map(|g| g.subject.as_str()))
                    .chain(memberships.iter().map(|m| m.principal.as_str()))
                    .chain(visits.iter().map(|v| v.principal.as_str())),
            )
            .await;
        Ok(OrgPeople {
            bindings,
            on_all_orgs,
            memberships,
            visits,
            people,
        })
    }

    /// Every Principal id read, once each.
    pub(crate) fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .listed()
            .into_iter()
            .chain(self.visits.iter().map(|v| v.principal.clone()))
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    /// One row per person who holds a role or whom the forge listed, keyed
    /// by Principal id (a binding under a handle and a membership of the
    /// same person are one row), by id.
    pub(crate) fn member_rows(&self) -> Vec<MemberRow> {
        let mut rows: BTreeMap<String, MemberRow> = BTreeMap::new();
        for b in &self.bindings {
            let row = self.row(&mut rows, &b.subject);
            row.bound = true;
            match &b.scope {
                scarab_identity::Scope::Org(_) => row.org_role = Some(b.role.as_str().to_string()),
                scarab_identity::Scope::Project { name, .. } => {
                    if !row.repositories.contains(name) {
                        row.repositories.push(name.clone());
                    }
                }
            }
        }
        for given in &self.on_all_orgs {
            let row = self.row(&mut rows, &given.subject);
            row.all_orgs_role = Some(given.role.as_str().to_string());
        }
        for m in &self.memberships {
            let row = self.row(&mut rows, &m.principal);
            row.forge_listed = true;
            row.seen_at = row.seen_at.max(Some(m.seen_at));
        }
        let mut out: Vec<MemberRow> = rows.into_values().collect();
        for r in &mut out {
            r.repositories.sort();
        }
        out
    }

    /// The visits of people who hold no role in the org and are not listed
    /// by the forge as its members.
    pub(crate) fn visitors(&self) -> Vec<Visitor> {
        let listed = self.listed();
        self.visits
            .iter()
            .filter(|v| !listed.contains(&v.principal))
            .map(|v| Visitor {
                person: self.people.person(&v.principal),
                first_seen_at: v.first_seen_at,
                last_seen_at: v.last_seen_at,
            })
            .collect()
    }

    /// The row of the person `reference` names, made on first sight.
    fn row<'a>(
        &self,
        rows: &'a mut BTreeMap<String, MemberRow>,
        reference: &str,
    ) -> &'a mut MemberRow {
        let person = self.people.person(reference);
        rows.entry(person.id.clone()).or_insert_with(|| MemberRow {
            claimed: self.people.get(reference).map(|r| r.claimed_at.is_some()),
            person,
            org_role: None,
            all_orgs_role: None,
            repositories: Vec::new(),
            bound: false,
            forge_listed: false,
            seen_at: None,
        })
    }

    /// The ids of the people who hold a role in the org or whom the forge
    /// listed as its members.
    fn listed(&self) -> HashSet<String> {
        self.bindings
            .iter()
            .map(|b| self.people.id(&b.subject))
            .chain(self.on_all_orgs.iter().map(|g| g.subject.clone()))
            .chain(self.memberships.iter().map(|m| m.principal.clone()))
            .collect()
    }
}
