//! Who an Environment's approvers are (ADR-0098): people, and the groups
//! that stand for the people in them.
//!
//! What is stored is a list of ids. [`Approvers`] is the one place that turns
//! it into people: [`rules`](Approvers::rules) for the callers that count
//! approvals, [`rules_for_approval`](Approvers::rules_for_approval) for the
//! approval being given, [`people`](Approvers::people) for what a page or a
//! message shows, [`checked`](Approvers::checked) for what an admin sends. A
//! group that cannot be found has no people, so nobody's approval counts
//! through it; a store that cannot be read is an error, never an empty group.

/// Whether an approval of an Environment approval gate still counts: its
/// approver holds Write on the Project and has not left the org since.
pub(crate) mod approval_standing;
/// Who asked for a Run, whose own approval an Environment may not count.
pub(crate) mod asked_by;
/// Who is in the forge teams an org's approvers name: when each is read, and
/// what a read that fails means.
pub mod forge_teams;

use std::collections::{BTreeMap, HashMap};

use scarab_identity::{
    names_a_group, ForgeGroup, IdentityStore, MemberGroup, MemberGroupError, MemberGroupId,
    MemberGroupKind, MemberGroupStore, NamedApproverEntry, OrgSecurityEventLog,
};
use scarab_project::{ApproverGroup, ApproverRules, EffectiveProtection, UnreadGroup};

use crate::base::approvers::forge_teams::{problem, too_old, ForgeTeams, NotJudged, TeamsRead};
use crate::base::error::ApiError;
use crate::base::orgs::typed_person;
use crate::base::people::{canonical_protection, NamedGroup, NamedTeam, People, ShowsPeople};

/// The stores that say who the approvers are.
#[derive(Clone, Copy, Default)]
pub(crate) struct Approvers<'a> {
    pub identities: Option<&'a dyn IdentityStore>,
    /// The groups Scarab keeps. `None` (a hand-built state): no org has one,
    /// so an entry that names a group is met by nobody.
    pub groups: Option<&'a dyn MemberGroupStore>,
    /// Where it is read that a member left the org after they were added.
    /// `None` counts every member.
    pub log: Option<&'a dyn OrgSecurityEventLog>,
    /// The forge teams. `None` (no login provider on a forge, a hand-built
    /// state): an entry that names one is met by nobody.
    pub teams: Option<&'a ForgeTeams>,
}

/// Whom a forge team's copy counts.
#[derive(Clone, Copy)]
pub(crate) enum TeamCopies<'a> {
    /// Everyone in it, however old it is: a list of waiting gates, whose
    /// approval then reads the team.
    AnyAge,
    /// Everyone in it while it is an hour old or less, else nobody.
    Recent,
    /// Everyone in it but for these teams, which gave no answer just now:
    /// why, by id.
    ReadNow(&'a HashMap<String, String>),
}

impl Approvers<'_> {
    /// `protection`, the effective rules of an Environment of `org`, with
    /// whom each approver stands for now, for a launch or a wait timer's
    /// release: no forge is asked, and a forge team last read over an hour ago
    /// counts nobody. `approvals` are the people (ids)
    /// whose approval is about to be judged: one who left the org after they
    /// were added to a group is not in it, even when a server from before
    /// groups left their row there.
    pub(crate) async fn rules(
        &self,
        org: &str,
        protection: &EffectiveProtection,
        approvals: &[String],
    ) -> Result<ApproverRules, String> {
        let rules = canonical_protection(self.identities, protection).await;
        let ids = group_ids(rules.approvers.iter().map(String::as_str));
        let groups = self.groups(org, &ids, approvals, TeamCopies::Recent).await;
        Ok(ApproverRules::new(
            rules,
            groups.map_err(|e| e.to_string())?,
        ))
    }

    /// [`rules`](Self::rules) for the approval `who` is giving: each forge
    /// team the rules name is read first, unless it was under a minute ago.
    /// One that gave no answer counts nobody and says why. With the rules
    /// comes what to answer `who` when they count through a team alone and
    /// asked about teams too often.
    pub(crate) async fn rules_for_approval(
        &self,
        org: &str,
        protection: &EffectiveProtection,
        approvals: &[String],
        who: &str,
    ) -> Result<(ApproverRules, Option<NotJudged>), NotJudged> {
        let rules = canonical_protection(self.identities, protection).await;
        let ids = group_ids(rules.approvers.iter().map(String::as_str));
        let read = match self.teams {
            Some(teams) => {
                let named = of_kind(&ids, MemberGroupKind::Forge);
                teams.read_for(who, org, &named).await?
            }
            None => TeamsRead::default(),
        };
        let copies = TeamCopies::ReadNow(&read.unanswered);
        let groups = self.groups(org, &ids, approvals, copies).await;
        let groups = groups.map_err(|e| NotJudged::Store(e.to_string()))?;
        Ok((ApproverRules::new(rules, groups), read.too_often))
    }

    /// `protection` with nobody looked up behind a group: for a check that
    /// reads the approver set and counts no approval.
    pub(crate) async fn entries(&self, protection: &EffectiveProtection) -> ApproverRules {
        let rules = canonical_protection(self.identities, protection).await;
        ApproverRules::new(rules, BTreeMap::new())
    }

    /// The people of each of `ids` that is a group of `org`; an id that is
    /// none is left out. `approvals` as for [`rules`](Self::rules): a list of
    /// waiting gates passes none and shows a gate that waits on someone who
    /// left the org; their approval is then refused.
    pub(crate) async fn groups(
        &self,
        org: &str,
        ids: &[String],
        approvals: &[String],
        copies: TeamCopies<'_>,
    ) -> Result<BTreeMap<String, ApproverGroup>, MemberGroupError> {
        let mut groups = self.scarab_groups(org, ids, approvals).await?;
        if let Some(teams) = self.teams {
            let named = of_kind(ids, MemberGroupKind::Forge);
            let found = teams.copies(org, &named).await?;
            let now = teams.now().await;
            groups.extend(found.into_iter().map(|g| {
                let unread = match copies {
                    TeamCopies::AnyAge => None,
                    TeamCopies::Recent => too_old(&g, now),
                    TeamCopies::ReadNow(unanswered) => unanswered.get(&g.id).cloned(),
                };
                (g.id.clone(), team_as_approver(&g, unread))
            }));
        }
        Ok(groups)
    }

    async fn scarab_groups(
        &self,
        org: &str,
        ids: &[String],
        approvals: &[String],
    ) -> Result<BTreeMap<String, ApproverGroup>, MemberGroupError> {
        let ids = of_kind(ids, MemberGroupKind::Scarab);
        let (Some(store), false) = (self.groups, ids.is_empty()) else {
            return Ok(BTreeMap::new());
        };
        let found = store.groups_by_id(org, &ids).await?;
        let judged: Vec<String> = approvals
            .iter()
            .filter(|a| {
                found
                    .iter()
                    .any(|g| g.members.iter().any(|m| &m.principal == *a))
            })
            .cloned()
            .collect();
        let left = match self.log {
            Some(log) if !judged.is_empty() => log.last_left(org, &judged).await?,
            _ => HashMap::new(),
        };
        Ok(found
            .into_iter()
            .map(|g| {
                let people = g
                    .members
                    .into_iter()
                    .filter(|m| left.get(&m.principal).is_none_or(|at| m.added_at > *at))
                    .map(|m| m.principal)
                    .collect();
                (
                    g.id,
                    ApproverGroup {
                        name: g.name,
                        people,
                        unread: None,
                    },
                )
            })
            .collect())
    }

    /// The people and the groups of `org` that `refs` name, looked up once,
    /// for display. `members` also reads who is in each group. A store error
    /// costs the names only: a group then shows as its id.
    pub(crate) async fn people<'r>(
        &self,
        org: &str,
        refs: impl IntoIterator<Item = &'r str>,
        members: bool,
    ) -> People {
        let refs: Vec<&str> = refs.into_iter().collect();
        let ids = group_ids(refs.iter().copied());
        let groups = self.named(org, &ids).await;
        let mut named = refs;
        if members {
            for (_, g) in &groups {
                named.extend(g.members.iter().map(String::as_str));
            }
        }
        let mut people = People::lookup(self.identities, named).await;
        people.name_groups(groups, members);
        people
    }

    /// Each of `ids` as a page names it.
    async fn named(&self, org: &str, ids: &[String]) -> Vec<(String, NamedGroup)> {
        let (scarab, teams) = match self.found(org, ids).await {
            Ok(found) => found,
            Err(e) => {
                tracing::warn!(org, error = %e, "could not read the groups an approver list names");
                return Vec::new();
            }
        };
        let now = match self.teams {
            Some(t) if !teams.is_empty() => t.now().await,
            _ => 0,
        };
        let scarab = scarab.into_iter().map(|g| {
            let named = NamedGroup {
                name: g.name,
                members: g.members.into_iter().map(|m| m.principal).collect(),
                team: None,
            };
            (g.id, named)
        });
        let teams = teams.into_iter().map(|g| {
            let named = NamedGroup {
                members: g.people().map(str::to_string).collect(),
                team: Some(NamedTeam {
                    read_at: g.read_at,
                    not_signed_in: not_signed_in(&g),
                    problem: problem(&g, now),
                }),
                name: g.path,
            };
            (g.id, named)
        });
        scarab.chain(teams).collect()
    }

    /// Those of `ids` that are groups of `org`, as stored: Scarab's, and
    /// forge teams.
    async fn found(
        &self,
        org: &str,
        ids: &[String],
    ) -> Result<(Vec<MemberGroup>, Vec<ForgeGroup>), MemberGroupError> {
        let scarab = match self.groups {
            Some(store) => {
                let named = of_kind(ids, MemberGroupKind::Scarab);
                store.groups_by_id(org, &named).await?
            }
            None => Vec::new(),
        };
        let teams = match self.teams {
            Some(teams) => {
                let named = of_kind(ids, MemberGroupKind::Forge);
                teams.copies(org, &named).await?
            }
            None => Vec::new(),
        };
        Ok((scarab, teams))
    }

    /// `value`, of `org`, with every person and group it names shown.
    /// `members` says whether the reader may see who is in a group: whoever
    /// may read the org.
    pub(crate) async fn shown<T: ShowsPeople>(&self, org: &str, mut value: T, members: bool) -> T {
        let people = self.people(org, value.refs(), members).await;
        value.show(&people);
        value
    }

    /// The approvers an admin sends for an Environment of `org`, as they are
    /// stored: each person's id, and each group's. Two entries that name one
    /// approver are one. 400 for an entry that is empty, or names nobody and
    /// no group of the org: a group of another org is refused in the same
    /// words as one that does not exist. An entry the Helm chart left waiting
    /// is kept while `stored`, the list this one replaces, has it.
    pub(crate) async fn checked(
        &self,
        org: &str,
        typed: &[String],
        stored: &[String],
    ) -> Result<Vec<String>, ApiError> {
        let ids = group_ids(typed.iter().map(String::as_str));
        let (scarab, teams) = self
            .found(org, &ids)
            .await
            .map_err(|e| ApiError::Unavailable(e.to_string()))?;
        let known: Vec<String> = scarab
            .into_iter()
            .map(|g| g.id)
            .chain(teams.into_iter().map(|g| g.id))
            .collect();
        let mut checked: Vec<String> = Vec::with_capacity(typed.len());
        for entry in typed {
            if entry.trim().is_empty() {
                return Err(ApiError::BadRequest("an approver must not be empty".into()));
            }
            let id = if !names_a_group(entry) {
                let person = typed_person(self.identities, entry).await?;
                // A list that named them already is saved as it is: the
                // entry never counts.
                if [entry, &person.id, &person.handle]
                    .iter()
                    .any(|name| stored.contains(name))
                {
                    if person.removed {
                        tracing::warn!(%org, person = %person.handle, "an approver list names a person whose access was removed; their approval never counts");
                    }
                } else {
                    person.refuse_removed()?;
                }
                person.id
            } else if known.contains(entry)
                || (stored.contains(entry) && NamedApproverEntry::parse_waiting(entry).is_some())
            {
                entry.clone()
            } else {
                return Err(ApiError::BadRequest(format!(
                    "`{entry}` is not a group of `{org}`"
                )));
            };
            if !checked.contains(&id) {
                checked.push(id);
            }
        }
        Ok(checked)
    }
}

/// `team` as an approver: the people in it, or nobody and why.
fn team_as_approver(team: &ForgeGroup, unread: Option<String>) -> ApproverGroup {
    let people = team.people().map(str::to_string).collect();
    match unread {
        None => ApproverGroup {
            name: team.path.clone(),
            people,
            unread: None,
        },
        Some(why) => ApproverGroup {
            name: team.path.clone(),
            people: Default::default(),
            unread: Some(UnreadGroup {
                last_known: people,
                why,
            }),
        },
    }
}

/// The logins of `team`'s members nobody has signed in as.
pub(crate) fn not_signed_in(team: &ForgeGroup) -> Vec<String> {
    let nobody = team.members.iter().filter(|m| m.person.is_none());
    nobody.map(|m| m.login.clone()).collect()
}

/// Those of `ids` that are a group's id of `kind`.
fn of_kind(ids: &[String], kind: MemberGroupKind) -> Vec<String> {
    ids.iter()
        .filter(|id| MemberGroupId::parse(id).is_some_and(|g| g.kind() == kind))
        .cloned()
        .collect()
}

/// The entries of `refs` that name a group, each once.
fn group_ids<'r>(refs: impl Iterator<Item = &'r str>) -> Vec<String> {
    let mut ids: Vec<String> = refs
        .filter(|r| names_a_group(r))
        .map(str::to_string)
        .collect();
    ids.sort();
    ids.dedup();
    ids
}
