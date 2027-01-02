//! Whose approvals an Environment's rules count (ADR-0037, ADR-0078 §1,
//! ADR-0098 §3).
//!
//! An [`EffectiveProtection`] holds approver entries: people's ids and member
//! groups' ids. It cannot say whose approval meets a group's entry, so it
//! counts nothing itself. [`ApproverRules`] is the same rules with each
//! group's people, and the only code that counts approvals.
//!
//! "Has approvers" is asked of the entries, never of the people: an empty
//! group holds the gate, and is never read as "no approvers", which would let
//! anyone with write approve.
//!
//! Where the Environment refuses self-approval (ADR 0112), whoever asked for
//! the Run ([`AskedBy`]) is taken out of the count here, so the approve route,
//! the lists of waiting gates, the wait timer's release and a launch agree.

use std::collections::{BTreeMap, BTreeSet};

use scarab_identity::names_a_group;

use crate::{AskedBy, EffectiveProtection};

/// A member group as an approver entry: what it is called, and whose approval
/// meets it. An empty `people` is met by nobody.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApproverGroup {
    /// What messages call it.
    pub name: String,
    /// The members' ids.
    pub people: BTreeSet<String>,
    /// Set when who is in the group is not known now: `people` is empty and
    /// this says why.
    pub unread: Option<UnreadGroup>,
}

/// A group whose members are not known now, such as a forge team the forge
/// gives no answer about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnreadGroup {
    /// The members as last read, too long ago to count anyone.
    pub last_known: BTreeSet<String>,
    /// Why, as a full sentence without its full stop.
    pub why: String,
}

/// Why approvals that met the rules once do not now
/// ([`ApproverRules::still_met`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoLongerMet {
    /// The people who approved are not in the groups any more: what is
    /// missing.
    Members(Vec<String>),
    /// They would do if each group were as it was last read, and that is too
    /// long ago: why each one is not known ([`UnreadGroup::why`]).
    Unread(Vec<String>),
    /// They would do if the approval of whoever asked for the Run counted:
    /// what is missing without it.
    Asked(Vec<String>),
}

/// An Environment's effective rules for one Project, with the people of each
/// member group its approvers name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApproverRules {
    rules: EffectiveProtection,
    groups: BTreeMap<String, ApproverGroup>,
    /// Who asked for the Run, where their approval does not count; `None`
    /// where it does.
    asked: Option<AskedBy>,
    /// Two different people must approve, because it is not known who asked.
    two_people: bool,
}

/// What a deploy from a ref needs of an Environment's rules
/// ([`ApproverRules::deploy_needs`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeployNeeds {
    /// Another ref: this one is not allowed, and there are no approvers.
    AllowedRef,
    /// No approval of its own: there are no approvers. But the Environment
    /// refuses self-approval, so a gate in front of the deploy must have been
    /// approved by somebody who did not ask for it.
    NotTheirOwn,
    /// An approval, and an allowed ref.
    Approval {
        ref_allowed: bool,
        /// The approver set a release is recorded with now.
        approver_set: (Vec<String>, Option<u32>),
        /// How old a release may be, in seconds.
        max_age_s: u32,
    },
}

/// How far an approval gate's approvals have come
/// ([`ApproverRules::waiting_on`]): how many count, and how many release it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalProgress {
    pub counted: usize,
    pub needed: usize,
}

/// Whose approval of a gate does not count, as a page says it
/// ([`ApproverRules::left_out`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftOut {
    /// The people who asked for the Run, as they are shown.
    pub people: Vec<String>,
    /// Whoever reads the page is one of them.
    pub viewer: bool,
    /// Somebody else asked too, and it is not known who.
    pub starter_unknown: bool,
    /// Two different people must approve because of it.
    pub two_people_needed: bool,
    /// Everyone else on the approver list together is not enough.
    pub nobody_left: bool,
}

/// An approval gate's release, from [`ApproverRules::release`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// When the wait timer runs out (unix ms): the gate releases from then.
    pub release_at: i64,
    /// The wait timer that applied, in seconds.
    pub timer_s: u32,
    /// The approver set the release is recorded with
    /// ([`EffectiveProtection::approver_set`]).
    pub approver_set: (Vec<String>, Option<u32>),
}

impl ApproverRules {
    /// `rules`, whose approvers name people by id, with the people of each
    /// group they name, by group id. A group `groups` lacks has no people.
    ///
    /// Where `rules` refuse self-approval, who asked is unknown until
    /// [`asked_by`](Self::asked_by) says: a caller that forgets it asks for two
    /// people, whatever [`UnknownStarter`](crate::UnknownStarter) the
    /// Environment has, and never lets one release their own Run.
    pub fn new(mut rules: EffectiveProtection, groups: BTreeMap<String, ApproverGroup>) -> Self {
        for list in [&mut rules.baseline_approvers, &mut rules.overlay_approvers] {
            let mut seen = BTreeSet::new();
            list.retain(|e| seen.insert(e.clone()));
        }
        let asked = rules.refuses_self_approval().then(AskedBy::unknown);
        Self {
            rules,
            groups,
            two_people: asked.is_some(),
            asked,
        }
    }

    /// These rules for a gate or a launch that `asked` asked for. The same
    /// rules where self-approval is allowed.
    pub fn asked_by(mut self, asked: AskedBy) -> Self {
        if self.asked.is_some() {
            self.two_people = asked.unknown && self.rules.unknown_starter_needs_two();
            self.asked = Some(asked);
        }
        self
    }

    /// Whether the approval of whoever asked for the Run does not count.
    pub fn refuses_self_approval(&self) -> bool {
        self.asked.is_some()
    }

    /// What a page says to `viewer` (an id) of the approvals that do not
    /// count; `None` where self-approval is allowed.
    pub fn left_out(&self, viewer: &str) -> Option<LeftOut> {
        let asked = self.asked.as_ref()?;
        Some(LeftOut {
            people: asked.people.iter().map(|p| p.shown.clone()).collect(),
            viewer: asked.includes(viewer),
            starter_unknown: asked.unknown,
            two_people_needed: self.two_people,
            nobody_left: self.nobody_left(),
        })
    }

    /// These rules as if self-approval were allowed.
    pub fn whoever_asked(&self) -> Self {
        Self {
            asked: None,
            two_people: false,
            ..self.clone()
        }
    }

    /// Whether `who`'s approval is left out because they asked for the Run,
    /// and would count otherwise: they are on a list or in a group of one, or
    /// there are no approvers, so anyone may approve.
    pub fn leaves_out(&self, who: &str) -> bool {
        self.asked_for_it(who)
            && (!self.has_approvers()
                || self.rules.approvers.iter().any(|e| {
                    e == who || self.groups.get(e).is_some_and(|g| g.people.contains(who))
                }))
    }

    /// Whether the gate waits for somebody who is not on the list: everyone on
    /// it together is not enough, and would be if it did not matter who asked.
    pub fn nobody_left(&self) -> bool {
        if self.asked.is_none() || !self.has_approvers() {
            return false;
        }
        let everyone = self.everyone_listed();
        !self.approval_violations(&everyone).is_empty()
            && self
                .whoever_asked()
                .approval_violations(&everyone)
                .is_empty()
    }

    /// The people on the lists and in their groups.
    fn everyone_listed(&self) -> Vec<String> {
        let groups = self
            .rules
            .approvers
            .iter()
            .filter_map(|e| self.groups.get(e));
        let people = self.rules.approvers.iter().filter(|e| !names_a_group(e));
        people
            .chain(groups.flat_map(|g| &g.people))
            .cloned()
            .collect()
    }

    fn asked_for_it(&self, who: &str) -> bool {
        self.asked.as_ref().is_some_and(|a| a.includes(who))
    }

    /// The entries of `list` but for the people who asked for the Run.
    fn others<'a>(&'a self, list: &'a [String]) -> impl Iterator<Item = &'a String> + 'a {
        list.iter().filter(|e| !self.asked_for_it(e))
    }

    /// The lists that name only people who asked for the Run, by whose they
    /// are. Nobody can meet such a list, and it is never read as an empty one,
    /// which would need no approval.
    fn emptied(&self) -> impl Iterator<Item = &'static str> + '_ {
        [
            ("the Environment", &self.rules.baseline_approvers),
            ("the repository", &self.rules.overlay_approvers),
        ]
        .into_iter()
        .filter(|(_, list)| !list.is_empty() && self.others(list).next().is_none())
        .map(|(whose, _)| whose)
    }

    /// Whether a deploy needs anyone's approval. Asked of the entries, never
    /// of the people.
    pub fn has_approvers(&self) -> bool {
        !self.rules.approvers.is_empty()
    }

    /// What a deploy from `git_ref` needs before it may use the
    /// Environment's authority; `None` when it needs nothing: the ref is
    /// allowed, there are no approvers, and whoever asked may approve.
    pub fn deploy_needs(&self, git_ref: &str) -> Option<DeployNeeds> {
        let ref_allowed = self.rules.ref_allowed(git_ref);
        if self.has_approvers() {
            return Some(DeployNeeds::Approval {
                ref_allowed,
                approver_set: self.rules.approver_set(),
                max_age_s: self.rules.approval_gate.max_approval_age_s,
            });
        }
        if !ref_allowed {
            return Some(DeployNeeds::AllowedRef);
        }
        self.refuses_self_approval()
            .then_some(DeployNeeds::NotTheirOwn)
    }

    /// How long a gate waits after its wait began, in seconds.
    pub fn wait_timer_s(&self) -> u32 {
        self.rules.effective_wait_timer_s()
    }

    /// Whether an approver entry names a member group.
    pub fn names_a_group(&self) -> bool {
        self.rules.approvers.iter().any(|e| names_a_group(e))
    }

    /// Whether an approval gate may release a deploy from `git_ref` carrying
    /// `approvals` (ids), its wait having begun at `wait_began_ms` (ADR-0078
    /// §1, §4): the ref is allowed and the approvals meet the rules, or every
    /// violation. Released, it says when the wait timer runs out and the
    /// approver set the release is recorded with.
    pub fn release(
        &self,
        git_ref: &str,
        approvals: &[String],
        wait_began_ms: i64,
    ) -> Result<Release, Vec<String>> {
        self.admits(git_ref, approvals)?;
        let timer_s = self.wait_timer_s();
        Ok(Release {
            release_at: wait_began_ms.saturating_add(i64::from(timer_s).saturating_mul(1000)),
            timer_s,
            approver_set: self.rules.approver_set(),
        })
    }

    /// Whether a deploy from `git_ref` carrying `approvals` may proceed: the
    /// ref is allowed and the approvals meet the rules. Returns every
    /// violation (empty = admitted).
    pub(crate) fn admits(&self, git_ref: &str, approvals: &[String]) -> Result<(), Vec<String>> {
        let mut violations = Vec::new();
        if !self.rules.ref_allowed(git_ref) {
            violations.push(format!("ref `{git_ref}` is not allowed to deploy here"));
        }
        violations.extend(self.approval_violations(approvals));
        if violations.is_empty() {
            Ok(())
        } else {
            Err(violations)
        }
    }

    /// Why each group whose members are not known now is not
    /// ([`UnreadGroup::why`]).
    pub fn unread(&self) -> impl Iterator<Item = &str> {
        self.rules
            .approvers
            .iter()
            .filter_map(|e| Some(self.groups.get(e)?.unread.as_ref()?.why.as_str()))
    }

    /// Whether approvals that met these rules once still do, now that a
    /// group's members may have changed (ADR-0098 §5), or somebody who approved
    /// has asked for the Run since (ADR 0112 §3). Rules that name only people
    /// have no members to change, so they always hold here where self-approval
    /// is allowed; a changed list is
    /// [`approver_set`](EffectiveProtection::approver_set)'s to find.
    pub fn still_met(&self, approvals: &[String]) -> Result<(), NoLongerMet> {
        if !self.names_a_group() && self.asked.is_none() {
            return Ok(());
        }
        let violations = self.approval_violations(approvals);
        if violations.is_empty() {
            return Ok(());
        }
        // A list of people holds but for who asked, whatever else the
        // approvals lack.
        if !self.names_a_group() {
            return Err(NoLongerMet::Asked(violations));
        }
        let why: Vec<String> = self.unread().map(str::to_string).collect();
        if !why.is_empty()
            && self
                .as_last_known()
                .approval_violations(approvals)
                .is_empty()
        {
            return Err(NoLongerMet::Unread(why));
        }
        let whoever = self.whoever_asked();
        if self.asked.is_some() && whoever.approval_violations(approvals).is_empty() {
            return Err(NoLongerMet::Asked(violations));
        }
        Err(NoLongerMet::Members(violations))
    }

    /// These rules with each group that is not known now as it was last read.
    fn as_last_known(&self) -> Self {
        let mut last = self.clone();
        for g in last.groups.values_mut() {
            if let Some(unread) = g.unread.take() {
                g.people = unread.last_known;
            }
        }
        last
    }

    /// How far the release's approvals have come, given `approvals`, when it
    /// still waits on `who`'s approval; `None` when it does not: `who` is not
    /// an approver, already approved, or their approval would meet nothing
    /// more. Approvals from anyone the rules do not name count for nothing.
    pub fn waiting_on(&self, approvals: &[String], who: &str) -> Option<ApprovalProgress> {
        self.awaits_approval_of(approvals, who)
            .then(|| self.progress(approvals))
    }

    /// The same for a gate that `approvals` are enough for and that nothing
    /// is going to release: an approval was given while a forge team could
    /// not be read, so nobody counted through it then. It waits on anyone
    /// whose approval counts, also on someone who approved: approving again
    /// counts every approval again. `None` while an approval is missing.
    pub fn waiting_on_again(&self, approvals: &[String], who: &str) -> Option<ApprovalProgress> {
        (self.approval_violations(approvals).is_empty() && self.counts_approval_of(who))
            .then(|| self.progress(approvals))
    }

    fn progress(&self, approvals: &[String]) -> ApprovalProgress {
        let needed = self.remaining(&[]);
        ApprovalProgress {
            counted: needed - self.remaining(approvals).min(needed),
            needed: needed.max(1),
        }
    }

    /// Whether an approval from `who` can count toward these rules at all,
    /// whoever else approved.
    pub fn counts_approval_of(&self, who: &str) -> bool {
        self.awaits_approval_of(&[], who)
    }

    /// Whether adding `who`'s approval to `approvals` would meet one more of
    /// [`approval_violations`](Self::approval_violations).
    fn awaits_approval_of(&self, approvals: &[String], who: &str) -> bool {
        if approvals.iter().any(|a| a == who) {
            return false;
        }
        let mut with = approvals.to_vec();
        with.push(who.to_string());
        self.approval_violations(&with) != self.approval_violations(approvals)
    }

    /// Whether `who`'s approval meets `entry`: they are the person it names,
    /// or a member of the group. Nobody who asked for the Run meets any.
    fn meets(&self, entry: &str, who: &str) -> bool {
        if self.asked_for_it(who) {
            return false;
        }
        if names_a_group(entry) {
            self.groups
                .get(entry)
                .is_some_and(|g| g.people.contains(who))
        } else {
            entry == who
        }
    }

    fn met(&self, entry: &str, approvals: &[String]) -> bool {
        approvals.iter().any(|a| self.meets(entry, a))
    }

    /// What `approvals` still lack (empty = enough). With no
    /// `required_approvals`, every entry must be met, and one person may meet
    /// several. With `n`, `n` different people from the baseline's entries
    /// together must approve, and every overlay entry must be met as well.
    /// Where self-approval is refused, the people who asked for the Run are on
    /// no list, and for an unknown one two different people must approve,
    /// unless the Environment asks for the usual approvals then.
    pub fn approval_violations(&self, approvals: &[String]) -> Vec<String> {
        let unmet = |entries: &[String]| -> Vec<String> {
            self.others(entries)
                .filter(|e| !self.met(e, approvals))
                .map(|e| self.missing(e))
                .collect()
        };
        let mut violations = match self.baseline_need() {
            None => unmet(&self.rules.approvers),
            Some(need) => {
                let mut violations = unmet(&self.rules.overlay_approvers);
                let have = self.baseline_people_among(approvals);
                if have < need {
                    violations.push(format!(
                        "needs {need} approval(s) from {}; has {have}",
                        self.others(&self.rules.baseline_approvers)
                            .map(|e| self.shown(e))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                violations
            }
        };
        if let Some(asked) = &self.asked {
            self.asked_violations(asked, approvals, &mut violations);
        }
        violations
    }

    /// What the approvals lack because of who `asked`, and, while anything is
    /// missing, whose approval is left out.
    fn asked_violations(&self, asked: &AskedBy, approvals: &[String], out: &mut Vec<String>) {
        out.extend(
            self.emptied()
                .map(|whose| format!("no other approver is on the list of {whose}")),
        );
        let have = self.people_among(approvals);
        if have < self.least_people() {
            out.push(if self.two_people {
                format!(
                    "Scarab does not know who started this Run, so 2 different people must \
                     approve; has {have}"
                )
            } else {
                "needs an approval from somebody who did not ask for this Run".to_string()
            });
            let listed = self.people_among(&self.everyone_listed());
            if self.has_approvers()
                && listed < self.least_people()
                && self.unread().next().is_none()
            {
                out.push(format!(
                    "the approver list has {listed} who can approve it: an admin must add another"
                ));
            }
        }
        if out.is_empty() {
            return;
        }
        let left_out = asked
            .people
            .iter()
            .filter(|p| p.ids.iter().any(|id| self.leaves_out(id)));
        out.extend(left_out.map(|p| {
            format!(
                "the approval of `{}` does not count: they started or reran this Run",
                p.shown
            )
        }));
    }

    /// How many different people must approve because of who asked, whatever
    /// the lists say: two when nobody knows who did and the Environment wants
    /// two then. With no approvers the lists ask for nobody, so one other
    /// person must.
    fn least_people(&self) -> usize {
        match &self.asked {
            Some(_) if self.two_people => 2,
            Some(_) if !self.has_approvers() => 1,
            _ => 0,
        }
    }

    /// How many different people's approvals count: on any entry, or, with no
    /// approvers, of anyone who did not ask for the Run.
    fn people_among(&self, approvals: &[String]) -> usize {
        let counts = |a: &&String| match self.has_approvers() {
            true => self.rules.approvers.iter().any(|e| self.meets(e, a)),
            false => !self.asked_for_it(a),
        };
        let people: BTreeSet<&String> = approvals.iter().filter(counts).collect();
        people.len()
    }

    fn missing(&self, entry: &str) -> String {
        match self.groups.get(entry) {
            _ if !names_a_group(entry) => format!("missing required approval from `{entry}`"),
            Some(g) if !g.people.is_empty() || g.unread.is_some() => {
                format!("missing required approval from a member of `{}`", g.name)
            }
            Some(g) => format!(
                "missing required approval from a member of `{}`, which has no members",
                g.name
            ),
            None => "missing required approval from a member of a group that no longer exists"
                .to_string(),
        }
    }

    fn shown(&self, entry: &str) -> String {
        match self.groups.get(entry) {
            _ if !names_a_group(entry) => format!("`{entry}`"),
            Some(g) => format!("members of `{}`", g.name),
            None => "a group that no longer exists".to_string(),
        }
    }

    /// How many different people of the baseline's must approve; `None` when
    /// every entry must be met. A count above the number of entries is capped
    /// at it when they are all people (a merge of two people can shorten the
    /// list). With a group the list's length says nothing about how many
    /// people there are, so the count stands. People who asked for the Run are
    /// not among them.
    fn baseline_need(&self) -> Option<usize> {
        let n = self.rules.approval_gate.required_approvals? as usize;
        let baseline = &self.rules.baseline_approvers;
        Some(if baseline.iter().any(|e| names_a_group(e)) {
            n
        } else {
            n.min(self.others(baseline).count())
        })
    }

    /// How many different people among `approvals` meet a baseline entry.
    fn baseline_people_among(&self, approvals: &[String]) -> usize {
        let people: BTreeSet<&String> = approvals
            .iter()
            .filter(|a| {
                self.rules
                    .baseline_approvers
                    .iter()
                    .any(|e| self.meets(e, a))
            })
            .collect();
        people.len()
    }

    /// How many more approvals are needed at least before
    /// [`approval_violations`](Self::approval_violations) is empty, counting
    /// one for each unmet entry that must be met. An overlay entry that is
    /// also a baseline one counts toward both.
    fn remaining(&self, approvals: &[String]) -> usize {
        let unmet = |e: &&String| !self.met(e, approvals);
        let listed = match self.baseline_need() {
            None => self.others(&self.rules.approvers).filter(unmet).count(),
            Some(need) => {
                let overlay = &self.rules.overlay_approvers;
                let shared = self
                    .others(overlay)
                    .filter(unmet)
                    .filter(|e| self.rules.baseline_approvers.contains(e))
                    .count();
                self.others(overlay).filter(unmet).count()
                    + need.saturating_sub(self.baseline_people_among(approvals) + shared)
            }
        };
        let people = self.least_people();
        (listed + self.emptied().count()).max(people.saturating_sub(self.people_among(approvals)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{effective_protection, EnvironmentProjectOverlay, EnvironmentProtectionRules};

    const PLATFORM: &str = "~g_00000000000000000000000000000001";
    const RELEASE: &str = "~g_00000000000000000000000000000002";

    fn strings(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    /// `baseline` with count `n`, and `overlay`'s entries, over the groups
    /// platform and release-managers with these members.
    fn rules(
        baseline: &[&str],
        n: Option<u32>,
        overlay: &[&str],
        platform: &[&str],
        release: &[&str],
    ) -> ApproverRules {
        let list = |approvers: &[&str]| EnvironmentProtectionRules {
            approvers: strings(approvers),
            ..Default::default()
        };
        let mut b = list(baseline);
        b.approval_gate.required_approvals = n;
        let o = EnvironmentProjectOverlay {
            org: "acme".into(),
            environment: "prod".into(),
            project: "web".into(),
            rules: list(overlay),
        };
        let group = |name: &str, people: &[&str]| ApproverGroup {
            name: name.into(),
            people: people.iter().map(|p| p.to_string()).collect(),
            unread: None,
        };
        ApproverRules::new(
            effective_protection(&b, Some(&o)),
            BTreeMap::from([
                (PLATFORM.into(), group("platform", platform)),
                (RELEASE.into(), group("release-managers", release)),
            ]),
        )
    }

    /// Who releases, by rule: the approvals (space separated) that do, and
    /// those that do not.
    #[test]
    fn a_member_meets_a_groups_entry_and_a_count_takes_different_people() {
        let (p, r) = (["bob", "cid"], ["cid", "dan"]);
        let gone = "~g_000000000000000000000000000000ff";
        #[rustfmt::skip]
        let cases = [
            ("a group", rules(&[PLATFORM], None, &[], &p, &r), vec!["bob", "cid"], vec!["", "amy", "dan"]),
            ("a person and a group", rules(&["amy", PLATFORM], None, &[], &p, &r), vec!["amy bob"], vec!["amy", "bob", "bob cid"]),
            ("a person listed and in the group", rules(&["bob", PLATFORM], None, &[], &p, &r), vec!["bob"], vec!["cid"]),
            ("two groups, one person in both", rules(&[PLATFORM, RELEASE], None, &[], &p, &r), vec!["cid", "bob dan"], vec!["bob", "dan"]),
            ("2 from one group", rules(&[PLATFORM], Some(2), &[], &p, &r), vec!["bob cid"], vec!["bob", "bob dan"]),
            ("2 from two groups, one person counts once", rules(&[PLATFORM, RELEASE], Some(2), &[], &p, &r), vec!["bob cid", "bob dan"], vec!["cid"]),
            ("more than the group has", rules(&[PLATFORM], Some(3), &[], &p, &r), vec![], vec!["bob cid", "bob cid dan"]),
            ("an overlay's group beside a count", rules(&["amy", "eve"], Some(1), &[PLATFORM], &p, &r), vec!["amy bob"], vec!["amy", "bob", "amy eve"]),
            ("an empty group", rules(&["amy", PLATFORM], None, &[], &[], &r), vec![], vec!["amy", "amy bob"]),
            ("an empty group alone", rules(&[PLATFORM], None, &[], &[], &r), vec![], vec!["", "amy", "bob"]),
            ("a deleted group", rules(&[gone], None, &[], &p, &r), vec![], vec!["", "amy", gone]),
            ("a deleted group and a count", rules(&["amy", gone], Some(2), &[], &p, &r), vec![], vec!["amy", "amy bob"]),
        ];
        for (what, rules, release, hold) in cases {
            assert!(rules.has_approvers(), "{what}: has approvers");
            let releases = |who: &str| {
                let approvals: Vec<String> = who.split_whitespace().map(String::from).collect();
                rules.release("refs/heads/main", &approvals, 0).is_ok()
            };
            for who in release {
                assert!(releases(who), "{what}: `{who}` releases");
            }
            for who in hold {
                assert!(!releases(who), "{what}: `{who}` does not");
            }
        }
    }

    /// cd43bf3: with `required_approvals = Some(n)`, n of the baseline's
    /// approvers must approve, and every overlay approver as well. The words
    /// name a group by its name.
    #[test]
    fn what_is_missing_is_said_by_name() {
        let p = rules(&["amy", "bob", "cid"], Some(2), &["olga"], &[], &[]);
        let lacks = |p: &ApproverRules, who: &[&str]| p.approval_violations(&strings(who));
        assert_eq!(
            lacks(&p, &["amy", "bob"]),
            vec!["missing required approval from `olga`".to_string()]
        );
        assert_eq!(
            lacks(&p, &["amy", "olga"]),
            vec!["needs 2 approval(s) from `amy`, `bob`, `cid`; has 1".to_string()]
        );
        let g = rules(&["amy", PLATFORM], None, &[], &["bob"], &[]);
        assert_eq!(
            lacks(&g, &["amy"]),
            vec!["missing required approval from a member of `platform`".to_string()]
        );
        let n = rules(&["amy", PLATFORM], Some(2), &[], &["bob"], &[]);
        assert_eq!(
            lacks(&n, &["amy"]),
            vec!["needs 2 approval(s) from `amy`, members of `platform`; has 1".to_string()]
        );
    }

    fn asked(people: &[&str], unknown: bool) -> AskedBy {
        AskedBy {
            people: people
                .iter()
                .map(|p| crate::Asker {
                    ids: [p.to_string()].into(),
                    shown: p.to_string(),
                })
                .collect(),
            unknown,
        }
    }

    /// `r` where the Environment refuses self-approval.
    fn refusing(r: ApproverRules) -> ApproverRules {
        let mut rules = r.rules;
        rules.approval_gate.self_approval = crate::SelfApproval::Refuse;
        ApproverRules::new(rules, r.groups)
    }

    /// [`refusing`], where an unknown starter needs the usual approvals.
    fn refusing_usual(r: ApproverRules) -> ApproverRules {
        let mut rules = r.rules;
        rules.approval_gate.unknown_starter = crate::UnknownStarter::UsualApprovals;
        refusing(ApproverRules::new(rules, r.groups))
    }

    /// An Environment that wants no more than its usual approvals when it is
    /// not known who started the Run.
    /// Kills: the setting not read; a page that says the starter is known where it
    /// only needs no second approval; one that also lets a known asker be
    /// counted, or asks for nobody where no approver is listed; a caller that
    /// never said who asked, and lets one person release their own Run.
    #[test]
    fn an_unknown_starter_may_need_the_usual_approvals() {
        let one = || refusing_usual(rules(&["amy", "bob"], Some(1), &[], &[], &[]));
        let nobody = || refusing_usual(rules(&[], None, &[], &[], &[]));
        let ok = |r: &ApproverRules, by: &[&str]| r.approval_violations(&strings(by)).is_empty();
        let unknown = one().asked_by(asked(&[], true));
        assert!(ok(&unknown, &["amy"]) && !ok(&unknown, &[]));
        let said = |r: &ApproverRules| {
            let left_out = r.left_out("amy").unwrap();
            (left_out.starter_unknown, left_out.two_people_needed)
        };
        assert_eq!(said(&unknown), (true, false));
        let known = one().asked_by(asked(&["amy"], false));
        assert_eq!(said(&known), (false, false));
        let two = refusing(rules(&["amy", "bob"], Some(1), &[], &[], &[]));
        assert_eq!(said(&two.asked_by(asked(&[], true))), (true, true));
        let reran = one().asked_by(asked(&["amy"], true));
        assert!(ok(&reran, &["bob"]) && !ok(&reran, &["amy"]));
        let unlisted = nobody().asked_by(asked(&[], true));
        assert!(ok(&unlisted, &["amy"]) && !ok(&unlisted, &[]));
        assert!(!ok(&one(), &["amy"]), "nobody said who asked");
    }

    /// Who releases a Run that `asked` asked for, by rule (ADR 0112 §1).
    /// Kills: an asker counted, alone or through a group; a list that names
    /// only askers read as one that needs nobody; an unknown starter who
    /// releases their own Run where one approval is enough; an Environment with
    /// no approvers that lets the starter release it (F6).
    #[test]
    fn whoever_asked_for_the_run_is_not_counted() {
        let p = ["bob", "cid"];
        let three = || rules(&["amy", "bob", "cid"], Some(2), &[], &[], &[]);
        let every = || rules(&["amy", "bob", "cid"], None, &[], &[], &[]);
        let one = || rules(&["amy", "bob"], Some(1), &[], &[], &[]);
        let sole = || rules(&["amy"], None, &[], &[], &[]);
        let group = || rules(&[PLATFORM], None, &[], &p, &[]);
        let count = || rules(&["amy", PLATFORM], Some(2), &[], &p, &[]);
        let overlay = || rules(&["bob"], None, &["amy"], &[], &[]);
        let nobody_listed = || rules(&[], None, &[], &[], &[]);
        #[rustfmt::skip]
        let cases = [
            ("2 of 3", three(), asked(&["amy"], false), vec!["bob cid"], vec!["bob", "amy bob"]),
            ("2 of 3, two asked", three(), asked(&["amy", "bob"], false), vec!["cid"], vec!["amy bob", ""]),
            ("2 of 3, all asked", three(), asked(&["amy", "bob", "cid"], false), vec![], vec!["", "amy bob cid"]),
            ("2 of 3, a schedule", three(), asked(&[], false), vec!["amy bob"], vec!["amy"]),
            ("every one", every(), asked(&["amy"], false), vec!["bob cid"], vec!["bob", "amy bob"]),
            ("every one, somebody off the list asked", every(), asked(&["zed"], false), vec!["amy bob cid"], vec!["bob cid"]),
            ("the sole approver", sole(), asked(&["amy"], false), vec![], vec!["", "amy", "amy bob"]),
            ("the sole approver, unknown", sole(), asked(&[], true), vec![], vec!["amy", "amy zed"]),
            ("1 of 2, a schedule", one(), asked(&[], false), vec!["amy", "bob"], vec!["", "zed"]),
            ("1 of 2, unknown", one(), asked(&[], true), vec!["amy bob"], vec!["amy", "bob", "amy zed"]),
            ("2 of 3, unknown and a Rerun", three(), asked(&["amy"], true), vec!["bob cid"], vec!["amy bob"]),
            ("a group", group(), asked(&["bob"], false), vec!["cid"], vec!["bob"]),
            ("a group, all asked", group(), asked(&["bob", "cid"], false), vec![], vec!["bob cid"]),
            ("a group, unknown", group(), asked(&[], true), vec!["bob cid"], vec!["bob", "bob zed"]),
            ("2 of a person and a group", count(), asked(&["amy"], false), vec!["bob cid"], vec!["amy bob"]),
            ("the repository's own approver", overlay(), asked(&["amy"], false), vec![], vec!["bob", "amy bob"]),
            ("no approvers", nobody_listed(), asked(&["amy"], false), vec!["bob", "zed"], vec!["", "amy"]),
            ("no approvers, a schedule", nobody_listed(), asked(&[], false), vec!["amy"], vec![""]),
            ("no approvers, unknown", nobody_listed(), asked(&[], true), vec!["amy bob"], vec!["amy"]),
        ];
        for (what, allowed, asked, release, hold) in cases {
            let given =
                |who: &str| -> Vec<String> { who.split_whitespace().map(String::from).collect() };
            // With `allow`, who asked changes nothing.
            let plain = allowed.clone().asked_by(asked.clone());
            assert!(!plain.refuses_self_approval(), "{what}");
            let r = refusing(allowed).asked_by(asked);
            for who in &release {
                let r = r.release("refs/heads/main", &given(who), 0);
                assert!(r.is_ok(), "{what}: `{who}` releases: {r:?}");
            }
            for who in &hold {
                let (now, later) = (
                    r.release("refs/heads/main", &given(who), 0).is_ok(),
                    r.still_met(&given(who)).is_ok(),
                );
                assert!(!now && !later, "{what}: `{who}` does not ({now}, {later})");
            }
        }
    }

    /// Kills: a gate nobody can release that does not say so, or names
    /// nobody; a caller that never said who asked and gets the plain rule.
    #[test]
    fn a_gate_with_no_approver_left_says_who_asked() {
        let sole = refusing(rules(&["amy"], None, &[], &[], &[]));
        let by_amy = sole.clone().asked_by(asked(&["amy"], false));
        assert!(by_amy.nobody_left() && by_amy.leaves_out("amy"));
        assert_eq!(
            by_amy.approval_violations(&strings(&["amy"])),
            vec![
                "no other approver is on the list of the Environment".to_string(),
                "the approval of `amy` does not count: they started or reran this Run".to_string(),
            ]
        );
        let unknown = sole.approval_violations(&strings(&["amy"]));
        assert_eq!(
            unknown,
            vec![
                "Scarab does not know who started this Run, so 2 different people must approve; \
                 has 1"
                    .to_string(),
                "the approver list has 1 who can approve it: an admin must add another".to_string(),
            ]
        );
        let two = refusing(rules(&["amy", "bob"], None, &[], &[], &[]));
        assert!(!two.asked_by(asked(&["amy"], false)).nobody_left());
    }

    /// Approvals that met the rules hold until a group loses the person; a
    /// list of people is never judged again here.
    #[test]
    fn approvals_stop_holding_when_the_approver_leaves_the_group() {
        let with = |people: &[&str]| rules(&[PLATFORM], None, &[], people, &[]);
        assert!(with(&["bob"]).still_met(&strings(&["bob"])).is_ok());
        assert!(with(&["cid"]).still_met(&strings(&["bob"])).is_err());
        assert!(rules(&["amy"], None, &[], &[], &[]).still_met(&[]).is_ok());

        // A group not read for too long counts nobody, and says so only
        // where it is what the approvals need.
        let unread = |entries: &[&str]| {
            let mut r = rules(entries, None, &[], &[], &["dan"]);
            r.groups.get_mut(PLATFORM).unwrap().unread = Some(UnreadGroup {
                last_known: ["bob".to_string()].into(),
                why: "platform was last read 74 min ago".into(),
            });
            r
        };
        let p = unread(&[PLATFORM]);
        assert!(!p.counts_approval_of("bob"));
        assert_eq!(
            p.still_met(&strings(&["bob"])),
            Err(NoLongerMet::Unread(vec![
                "platform was last read 74 min ago".into()
            ]))
        );
        assert!(matches!(
            p.still_met(&strings(&["zed"])),
            Err(NoLongerMet::Members(_))
        ));
        assert_eq!(unread(&[RELEASE]).unread().count(), 0);
        assert!(unread(&[RELEASE]).still_met(&strings(&["dan"])).is_ok());
    }

    /// Every rule over three people, two groups and an overlay, against every
    /// set of approvals: the progress shown reaches what is needed exactly
    /// when nothing is missing, and one more approval never moves it back.
    /// With people only, each answer is the one from before groups. The same
    /// where self-approval is refused, whoever asked: and there nobody who
    /// asked releases it alone.
    #[test]
    fn progress_agrees_with_what_is_missing_for_every_small_rule() {
        let entries = ["amy", "bob", PLATFORM, RELEASE];
        let people = ["amy", "bob", "cid", "zed"];
        let subset = |xs: &[&'static str], bits: usize| -> Vec<&'static str> {
            xs.iter()
                .enumerate()
                .filter(|(i, _)| bits & (1 << i) != 0)
                .map(|(_, x)| *x)
                .collect()
        };
        let mut checked = 0;
        let asks = [
            None,
            Some(asked(&[], false)),
            Some(asked(&["amy"], false)),
            Some(asked(&["amy", "cid"], false)),
            Some(asked(&[], true)),
            Some(asked(&["bob"], true)),
        ];
        for (b, o, who_asked) in
            (0..16 * 16 * asks.len()).map(|i| (i % 16, i / 16 % 16, &asks[i / 256]))
        {
            for n in [None, Some(1), Some(2), Some(3)] {
                let (baseline, overlay) = (subset(&entries, b), subset(&entries, o));
                let mut r = rules(&baseline, n, &overlay, &["bob", "cid"], &["cid"]);
                if let Some(asked) = who_asked {
                    r = refusing(r).asked_by(asked.clone());
                } else if !r.has_approvers() {
                    continue;
                }
                let needed = r.remaining(&[]);
                for a in 0..16 {
                    let approvals = strings(&subset(&people, a));
                    let left = r.remaining(&approvals);
                    let case =
                        format!("{baseline:?} n={n:?} + {overlay:?}, {approvals:?}, {who_asked:?}");
                    // Nobody releases what they asked for, and an unknown
                    // starter is not enough on their own.
                    if let Some(asked) = who_asked {
                        let others = approvals.iter().filter(|a| !asked.includes(a)).count();
                        if left == 0 {
                            assert!(others > usize::from(asked.unknown), "{case}");
                        }
                    }
                    assert!(left <= needed, "{case}");
                    assert_eq!(
                        left == 0,
                        r.approval_violations(&approvals).is_empty(),
                        "{case}"
                    );
                    for who in people {
                        let mut more = approvals.clone();
                        more.push(who.into());
                        assert!(r.remaining(&more) <= left, "{case} then {who}");
                    }
                    if !r.names_a_group() && who_asked.is_none() {
                        let before = before_groups(&r.rules, &approvals);
                        assert_eq!(r.approval_violations(&approvals), before.0, "{case}");
                        assert_eq!((needed - left, needed), before.1, "{case}");
                    }
                    checked += 1;
                }
            }
        }
        assert!(checked > 10_000, "{checked}");

        // Someone the baseline names counts even where the overlay's own
        // approver would be enough for the count.
        let r = rules(&["amy", "bob"], Some(1), &["amy"], &[], &[]);
        assert!(r.counts_approval_of("bob"));
        assert!(!r.counts_approval_of("zed"));
        assert_eq!(r.waiting_on(&strings(&["amy"]), "bob"), None);

        // Enough approvals and still not released: anyone who counts may
        // approve again, whoever approved. While one is missing, nobody.
        let all = Some(ApprovalProgress {
            counted: 1,
            needed: 1,
        });
        for (who, waits) in [("amy", all), ("bob", all), ("zed", None)] {
            assert_eq!(r.waiting_on_again(&strings(&["amy"]), who), waits, "{who}");
            assert_eq!(r.waiting_on_again(&strings(&["bob"]), who), None, "{who}");
        }
    }

    /// What the counting said before an entry could name a group: what is
    /// missing, and (counted, needed).
    fn before_groups(
        p: &EffectiveProtection,
        approvals: &[String],
    ) -> (Vec<String>, (usize, usize)) {
        let approved = |a: &&String| approvals.contains(a);
        let missing = |a: &String| format!("missing required approval from `{a}`");
        let Some(n) = p.approval_gate.required_approvals else {
            let lacks: Vec<_> = p
                .approvers
                .iter()
                .filter(|a| !approved(a))
                .map(missing)
                .collect();
            let counted = p.approvers.iter().filter(approved).count();
            return (lacks, (counted, p.approvers.len()));
        };
        let need = (n as usize).min(p.baseline_approvers.len());
        let have = p.baseline_approvers.iter().filter(approved).count();
        let mut lacks: Vec<_> = p
            .overlay_approvers
            .iter()
            .filter(|a| !approved(a))
            .map(missing)
            .collect();
        if have < need {
            let names: Vec<_> = p
                .baseline_approvers
                .iter()
                .map(|a| format!("`{a}`"))
                .collect();
            lacks.push(format!(
                "needs {need} approval(s) from {}; has {have}",
                names.join(", ")
            ));
        }
        let shared = p
            .overlay_approvers
            .iter()
            .filter(|a| p.baseline_approvers.contains(a))
            .count();
        let baseline_only = p
            .baseline_approvers
            .iter()
            .filter(|a| approved(a) && !p.overlay_approvers.contains(a))
            .count();
        let counted = p.overlay_approvers.iter().filter(approved).count()
            + baseline_only.min(need.max(shared) - shared);
        (
            lacks,
            (
                counted,
                p.overlay_approvers.len() - shared + need.max(shared),
            ),
        )
    }
}
