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

use std::collections::{BTreeMap, BTreeSet};

use scarab_identity::names_a_group;

use crate::EffectiveProtection;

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
}

/// An Environment's effective rules for one Project, with the people of each
/// member group its approvers name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApproverRules {
    rules: EffectiveProtection,
    groups: BTreeMap<String, ApproverGroup>,
}

/// What a deploy from a ref needs of an Environment's rules
/// ([`ApproverRules::deploy_needs`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeployNeeds {
    /// Another ref: this one is not allowed, and there are no approvers.
    AllowedRef,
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
    pub fn new(mut rules: EffectiveProtection, groups: BTreeMap<String, ApproverGroup>) -> Self {
        for list in [&mut rules.baseline_approvers, &mut rules.overlay_approvers] {
            let mut seen = BTreeSet::new();
            list.retain(|e| seen.insert(e.clone()));
        }
        Self { rules, groups }
    }

    /// Whether a deploy needs anyone's approval. Asked of the entries, never
    /// of the people.
    pub fn has_approvers(&self) -> bool {
        !self.rules.approvers.is_empty()
    }

    /// What a deploy from `git_ref` needs before it may use the
    /// Environment's authority; `None` when it needs nothing: the ref is
    /// allowed and there are no approvers.
    pub fn deploy_needs(&self, git_ref: &str) -> Option<DeployNeeds> {
        let ref_allowed = self.rules.ref_allowed(git_ref);
        if self.has_approvers() {
            return Some(DeployNeeds::Approval {
                ref_allowed,
                approver_set: self.rules.approver_set(),
                max_age_s: self.rules.approval_gate.max_approval_age_s,
            });
        }
        (!ref_allowed).then_some(DeployNeeds::AllowedRef)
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
    /// group's members may have changed (ADR-0098 §5). Rules that name only people have no members to change, so
    /// they always hold here; a changed list is
    /// [`approver_set`](EffectiveProtection::approver_set)'s to find.
    pub fn still_met(&self, approvals: &[String]) -> Result<(), NoLongerMet> {
        if !self.names_a_group() {
            return Ok(());
        }
        let violations = self.approval_violations(approvals);
        if violations.is_empty() {
            return Ok(());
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
    /// or a member of the group.
    fn meets(&self, entry: &str, who: &str) -> bool {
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
    pub fn approval_violations(&self, approvals: &[String]) -> Vec<String> {
        let unmet = |entries: &[String]| -> Vec<String> {
            entries
                .iter()
                .filter(|e| !self.met(e, approvals))
                .map(|e| self.missing(e))
                .collect()
        };
        let Some(need) = self.baseline_need() else {
            return unmet(&self.rules.approvers);
        };
        let mut violations = unmet(&self.rules.overlay_approvers);
        let have = self.baseline_people_among(approvals);
        if have < need {
            violations.push(format!(
                "needs {need} approval(s) from {}; has {have}",
                self.rules
                    .baseline_approvers
                    .iter()
                    .map(|e| self.shown(e))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        violations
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
    /// people there are, so the count stands.
    fn baseline_need(&self) -> Option<usize> {
        let n = self.rules.approval_gate.required_approvals? as usize;
        let baseline = &self.rules.baseline_approvers;
        Some(if baseline.iter().any(|e| names_a_group(e)) {
            n
        } else {
            n.min(baseline.len())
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
        let Some(need) = self.baseline_need() else {
            return self.rules.approvers.iter().filter(unmet).count();
        };
        let overlay = &self.rules.overlay_approvers;
        let shared = overlay
            .iter()
            .filter(unmet)
            .filter(|e| self.rules.baseline_approvers.contains(e))
            .count();
        overlay.iter().filter(unmet).count()
            + need.saturating_sub(self.baseline_people_among(approvals) + shared)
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
    /// With people only, each answer is the one from before groups.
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
        for b in 0..16 {
            for o in 0..16 {
                for n in [None, Some(1), Some(2), Some(3)] {
                    let (baseline, overlay) = (subset(&entries, b), subset(&entries, o));
                    let r = rules(&baseline, n, &overlay, &["bob", "cid"], &["cid"]);
                    if !r.has_approvers() {
                        continue;
                    }
                    let needed = r.remaining(&[]);
                    for a in 0..16 {
                        let approvals = strings(&subset(&people, a));
                        let left = r.remaining(&approvals);
                        let case = format!("{baseline:?} n={n:?} + {overlay:?}, {approvals:?}");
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
                        if !r.names_a_group() {
                            let before = before_groups(&r.rules, &approvals);
                            assert_eq!(r.approval_violations(&approvals), before.0, "{case}");
                            assert_eq!((needed - left, needed), before.1, "{case}");
                        }
                        checked += 1;
                    }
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
