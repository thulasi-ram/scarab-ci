//! Which Environment governance edits **loosen** it (ADR-0073 §3): the rules
//! that decide whether a conditional crown-jewel write needs a step-up.
//!
//! [`EnvironmentGovernanceChange::loosenings`] compares what the change
//! expects to be stored with what it is about to write and returns one
//! [`Loosening`] per way the write widens what may deploy, who must agree,
//! or what a step may do; empty means the write tightens or changes nothing
//! that matters. The rules are **fail-closed**: when in doubt a change counts
//! as a loosening, because a false positive costs one passkey tap and a
//! false negative is the hole step-up exists to close.

use scarab_identity::names_a_group;

use crate::{
    glob_match, EnvironmentGovernanceChange, EnvironmentProjectEligibility,
    EnvironmentProjectPrivilegeGrant, EnvironmentProtectionRules, ReplaceWaitingRuns, SelfApproval,
    UnknownStarter,
};

/// One way a governance write loosens an Environment, in words a human
/// confirming it reads ("removes approver `amy`").
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Loosening {
    pub what: String,
}

impl Loosening {
    fn new(what: impl Into<String>) -> Self {
        Self { what: what.into() }
    }
}

/// An approver entry as a change is judged and described.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedApprover {
    /// The person's or the group's id: what the judgement compares.
    pub id: String,
    /// What a person reads: a handle, or a group's name. Two entries may
    /// share one.
    pub shown: String,
}

/// Protection rules whose approvers are ids, and what each id is called.
struct Judged {
    rules: EnvironmentProtectionRules,
    names: Vec<NamedApprover>,
}

impl Judged {
    fn new(rules: &EnvironmentProtectionRules, named: impl Fn(&str) -> NamedApprover) -> Self {
        let names: Vec<_> = rules.approvers.iter().map(|a| named(a)).collect();
        Self {
            rules: EnvironmentProtectionRules {
                approvers: names.iter().map(|n| n.id.clone()).collect(),
                ..rules.clone()
            },
            names,
        }
    }

    /// The entries of this list that `other` lacks, by what they are called.
    fn not_in<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a str> {
        self.names
            .iter()
            .filter(|n| !other.rules.approvers.contains(&n.id))
            .map(|n| n.shown.as_str())
    }

    fn names_a_group(&self) -> bool {
        self.rules.approvers.iter().any(|a| names_a_group(a))
    }

    /// The least number of different people whose approvals can release a
    /// gate under this list alone, whoever is in its groups: the count when
    /// one is set. With none, each person listed; any of them may also be in
    /// every group listed, so a group adds nobody, and groups alone need one.
    fn fewest_people(&self) -> usize {
        match self.rules.approval_gate.required_approvals {
            Some(n) => n as usize,
            None if self.rules.approvers.is_empty() => 0,
            None => self
                .rules
                .approvers
                .iter()
                .filter(|a| !names_a_group(a))
                .count()
                .max(1),
        }
    }
}

impl EnvironmentGovernanceChange<'_> {
    /// How the change loosens what it expects to replace, naming each
    /// approver by its stored entry. See
    /// [`loosenings_naming_approvers`](Self::loosenings_naming_approvers).
    pub fn loosenings(&self) -> Vec<Loosening> {
        self.loosenings_naming_approvers(|a| NamedApprover {
            id: a.to_string(),
            shown: a.to_string(),
        })
    }

    /// How the change loosens what it expects to replace: one [`Loosening`]
    /// per way, empty when it tightens or changes nothing that matters.
    ///
    /// `named` turns a stored approver entry into the id that is compared and
    /// what a person reads for it, so the words name people as they are typed
    /// and two entries that read alike stay two.
    ///
    /// A change that expects nothing was judged against nothing, so it
    /// counts as a loosening.
    pub fn loosenings_naming_approvers(
        &self,
        named: impl Fn(&str) -> NamedApprover,
    ) -> Vec<Loosening> {
        let judged = |rules: &EnvironmentProtectionRules| Judged::new(rules, &named);
        let unread = || vec![Loosening::new("replaces what is stored without reading it")];
        match *self {
            Self::Baseline {
                rules, expected, ..
            } => match expected {
                Some(old) => protection_loosenings(&judged(old), &judged(rules)),
                None => unread(),
            },
            Self::Eligibility {
                eligibility,
                expected,
                ..
            } => match expected {
                Some(old) => eligibility_loosenings(old, eligibility),
                None => unread(),
            },
            Self::ProjectOverlay { overlay, expected } => match expected {
                Some(old) => {
                    overlay_loosenings(old.map(|o| judged(&o.rules)), &judged(&overlay.rules))
                }
                None => unread(),
            },
            Self::ProjectPrivilegeGrant { grant, expected } => match expected {
                Some(old) => privilege_grant_loosenings(old, grant),
                None => unread(),
            },
        }
    }
}

/// Does every name `inner` matches also match `outer`? Both are `*`-globs
/// (the only wildcard [`glob_match`] knows).
///
/// Decided by matching `outer` against `inner` **as text**, so each `*` in
/// `inner` is a literal character that only a `*` in `outer` can consume —
/// whatever an inner `*` stands for, the outer `*` that ate it stands for
/// too. That makes a `true` sound (L(inner) ⊆ L(outer)). It is not complete:
/// a few containments it cannot see answer `false`, which reads as a
/// loosening — the fail-closed direction.
pub fn glob_subsumes(outer: &str, inner: &str) -> bool {
    outer == inner || glob_match(outer, inner)
}

/// Is `pattern` covered by some pattern in `old`?
fn covered(old: &[String], pattern: &str) -> bool {
    old.iter().any(|o| glob_subsumes(o, pattern))
}

/// E1 — how replacing protection rules `old` with `new` loosens them (the
/// baseline; an overlay is [`overlay_loosenings`]):
///
/// - an approver dropped, or one added where only some of the approvers
///   must approve (`required_approvals` set);
/// - allowed refs widened: a restricted list made empty (any ref), or a new
///   glob no old one covers. An unrestricted (empty) list can only tighten;
/// - a shorter wait timer;
/// - `require_reason` switched off;
/// - the approval gate's settings (ADR-0078 §3): fewer required approvals,
///   a longer maximum approval age, or a longer or removed expiry on the
///   gate the Environment adds. Where the list names a member group, also a
///   count set where there was none. Switching between adding a gate and
///   refusing the Run is never one: both keep the authority behind an
///   approval. Letting a newer Run replace waiting Runs (ADR-0092 §3) is
///   one, and so is letting whoever asked for a Run approve it (ADR 0112 §1).
fn protection_loosenings(old_list: &Judged, new_list: &Judged) -> Vec<Loosening> {
    let (old, new) = (&old_list.rules, &new_list.rules);
    let mut out: Vec<Loosening> = old_list
        .not_in(new_list)
        .map(|a| Loosening::new(format!("removes approver `{a}`")))
        .collect();
    if !old.allowed_refs.is_empty() {
        if new.allowed_refs.is_empty() {
            out.push(Loosening::new("allows any ref"));
        } else {
            for g in &new.allowed_refs {
                if !covered(&old.allowed_refs, g) {
                    out.push(Loosening::new(format!("widens allowed refs: `{g}`")));
                }
            }
        }
    }
    if new.wait_timer_s < old.wait_timer_s {
        out.push(Loosening::new(format!(
            "shortens the wait timer from {} s to {} s",
            old.wait_timer_s, new.wait_timer_s
        )));
    }
    if old.require_reason && !new.require_reason {
        out.push(Loosening::new("no longer requires a reason"));
    }
    out.extend(approval_gate_loosenings(old_list, new_list));
    out
}

/// The approval-gate part of [`protection_loosenings`].
fn approval_gate_loosenings(old: &Judged, new: &Judged) -> Vec<Loosening> {
    let (o, n) = (&old.rules.approval_gate, &new.rules.approval_gate);
    let mut out = Vec::new();
    if o.required_approvals != n.required_approvals {
        out.extend(count_loosening(old, new));
    }
    // With a count, an added approver is one more principal who can make up
    // that count, not one more who must approve.
    if let Some(count) = n.required_approvals {
        for a in new.not_in(old) {
            out.push(Loosening::new(format!(
                "adds approver `{a}`, and only {count} of the approvers must approve"
            )));
        }
    }
    if n.max_approval_age_s > o.max_approval_age_s {
        out.push(Loosening::new(format!(
            "raises the maximum approval age from {} s to {} s",
            o.max_approval_age_s, n.max_approval_age_s
        )));
    }
    match (o.added_gate_expiry_s, n.added_gate_expiry_s) {
        (Some(_), None) => out.push(Loosening::new("removes the added gate's expiry")),
        (Some(a), Some(b)) if b > a => out.push(Loosening::new(format!(
            "lengthens the added gate's expiry from {a} s to {b} s"
        ))),
        _ => {}
    }
    if o.replace_waiting_runs == ReplaceWaitingRuns::Refuse
        && n.replace_waiting_runs == ReplaceWaitingRuns::Allow
    {
        out.push(Loosening::new(
            "lets a newer Run replace Runs that have not started deploying",
        ));
    }
    if o.self_approval == SelfApproval::Refuse && n.self_approval == SelfApproval::Allow {
        out.push(Loosening::new(
            "lets the person who started a Run approve it",
        ));
    }
    if o.unknown_starter == UnknownStarter::TwoApprovals
        && n.unknown_starter == UnknownStarter::UsualApprovals
    {
        out.push(Loosening::new(
            "no longer needs two approvals when it is not known who started a Run",
        ));
    }
    out
}

/// How a required count set, changed or cleared loosens the list: fewer
/// people must approve. With a member group in either list the number of
/// entries says nothing about people, so what is compared is the least number
/// of different people who can release the gate. A count set where every
/// entry had to be met is then always a loosening: two people of one group
/// make up a count of 2, where before each group had to agree.
fn count_loosening(old: &Judged, new: &Judged) -> Option<Loosening> {
    if !old.names_a_group() && !new.names_a_group() {
        // `None` requires every approver of its own list.
        let required = |l: &Judged| {
            l.rules
                .approval_gate
                .required_approvals
                .map_or(l.rules.approvers.len(), |n| n as usize)
        };
        return (required(new) < required(old)).then(|| {
            Loosening::new(format!(
                "lowers the approvals an approval gate needs from {} to {}",
                required(old),
                required(new)
            ))
        });
    }
    let (before, after) = (old.fewest_people(), new.fewest_people());
    if after < before {
        return Some(Loosening::new(format!(
            "lowers how many people must approve from {before} to {after}"
        )));
    }
    let every_entry = old.rules.approval_gate.required_approvals.is_none();
    (every_entry && !old.names.is_empty()).then(|| {
        let names: Vec<String> = old.names.iter().map(|n| format!("`{}`", n.shown)).collect();
        Loosening::new(format!(
            "no longer needs an approval for each of {}: any {after} of the approvers' people \
             are enough",
            names.join(", ")
        ))
    })
}

/// E1 for one Project's overlay: the protection rules as above (no overlay
/// yet reads as the permissive default, so creating one never loosens).
fn overlay_loosenings(old: Option<Judged>, new: &Judged) -> Vec<Loosening> {
    let old = old.unwrap_or(Judged {
        rules: EnvironmentProtectionRules::default(),
        names: Vec::new(),
    });
    protection_loosenings(&old, new)
}

/// E2 — how replacing eligibility `old` with `new` loosens it: opening it to
/// every Project, or a new pattern no old one covers. From every Project,
/// nothing can loosen.
fn eligibility_loosenings(
    old: &EnvironmentProjectEligibility,
    new: &EnvironmentProjectEligibility,
) -> Vec<Loosening> {
    use EnvironmentProjectEligibility::{AllProjects, Projects};
    match (old, new) {
        (AllProjects, _) => Vec::new(),
        (Projects(_), AllProjects) => vec![Loosening::new("admits every project")],
        // Patterns match Project names ignoring ASCII case, so they are
        // compared that way: `Web*` → `web*` widens nothing.
        (Projects(p), Projects(q)) => {
            let old: Vec<String> = p.iter().map(|g| g.to_ascii_lowercase()).collect();
            q.iter()
                .filter(|g| !covered(&old, &g.to_ascii_lowercase()))
                .map(|g| Loosening::new(format!("admits projects matching `{g}`")))
                .collect()
        }
    }
}

/// E4 — how replacing one Project's privilege grant `old` (none = an empty
/// whitelist without the overlay permission) with `new` loosens it: a digest
/// not granted before, `privileged` switched on or a capability added for a
/// digest that was, or the raw `k8s_overlay` permission switched on.
fn privilege_grant_loosenings(
    old: Option<&EnvironmentProjectPrivilegeGrant>,
    new: &EnvironmentProjectPrivilegeGrant,
) -> Vec<Loosening> {
    let old_images = old.map_or(&[][..], |g| &g.privileged_images[..]);
    let mut out = Vec::new();
    for image in &new.privileged_images {
        let digest = &image.image_digest;
        // A digest listed twice before is read as the union of its entries.
        let before: Vec<_> = old_images
            .iter()
            .filter(|o| &o.image_digest == digest)
            .collect();
        if before.is_empty() {
            out.push(Loosening::new(format!("grants image `{digest}`")));
            continue;
        }
        if image.privileged && !before.iter().any(|o| o.privileged) {
            out.push(Loosening::new(format!(
                "lets image `{digest}` run privileged"
            )));
        }
        for cap in &image.capabilities {
            if !before.iter().any(|o| o.capabilities.contains(cap)) {
                out.push(Loosening::new(format!(
                    "lets image `{digest}` add capability `{cap}`"
                )));
            }
        }
    }
    if new.permit_k8s_overlay && !old.is_some_and(|g| g.permit_k8s_overlay) {
        out.push(Loosening::new("permits a raw k8s_overlay"));
    }
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsumption_reads_inner_stars_literally() {
        assert!(glob_subsumes("refs/heads/*", "refs/heads/main"));
        assert!(glob_subsumes("refs/heads/*", "refs/heads/release-*"));
        assert!(glob_subsumes("*", "anything*at*all"));
        assert!(glob_subsumes("main", "main"));
        // An inner `*` is not a literal an outer literal can match.
        assert!(!glob_subsumes("refs/heads/main", "refs/heads/*"));
        assert!(!glob_subsumes("refs/heads/r*", "refs/heads/*"));
        assert!(!glob_subsumes("refs/tags/*", "refs/heads/main"));
    }

    fn rules(approvers: &[&str], required: Option<u32>) -> EnvironmentProtectionRules {
        let mut r = EnvironmentProtectionRules {
            approvers: approvers.iter().map(|a| a.to_string()).collect(),
            ..Default::default()
        };
        r.approval_gate.required_approvals = required;
        r
    }

    /// cd43bf3: with a count set, an added approver widens who can make up the
    /// count, so it loosens. With every approver required it tightens.
    #[test]
    fn adding_an_approver_loosens_only_where_a_count_is_set() {
        let added = |old, new| judged(&old, &new, str::to_string);
        assert_eq!(
            added(
                rules(&["a", "b"], Some(1)),
                rules(&["a", "b", "x"], Some(1))
            ),
            vec!["adds approver `x`, and only 1 of the approvers must approve".to_string()]
        );
        // `[a]` with every one required to `[a, b]` with 1 required: the
        // count stays 1, and `b` alone can now release.
        assert_eq!(
            added(rules(&["a"], None), rules(&["a", "b"], Some(1))),
            vec!["adds approver `b`, and only 1 of the approvers must approve".to_string()]
        );
        assert!(added(rules(&["a"], None), rules(&["a", "b"], None)).is_empty());
        assert!(added(rules(&["a", "b"], Some(1)), rules(&["a", "b"], Some(2))).is_empty());
    }

    /// Kills: a maintainer who turns the rule off without a passkey or an
    /// Admin, and one asked for a passkey to turn it on.
    #[test]
    fn letting_the_starter_approve_again_loosens() {
        let allow = rules(&["a"], None);
        let mut refuse = allow.clone();
        refuse.approval_gate.self_approval = SelfApproval::Refuse;
        assert_eq!(
            judged(&refuse, &allow, str::to_string),
            vec!["lets the person who started a Run approve it"]
        );
        assert!(judged(&allow, &refuse, str::to_string).is_empty());

        let mut usual = refuse.clone();
        usual.approval_gate.unknown_starter = UnknownStarter::UsualApprovals;
        assert_eq!(
            judged(&refuse, &usual, str::to_string),
            vec!["no longer needs two approvals when it is not known who started a Run"]
        );
        assert!(judged(&usual, &refuse, str::to_string).is_empty());
    }

    /// How replacing `old` with `new` loosens, with `shown` naming an entry.
    fn judged(
        old: &EnvironmentProtectionRules,
        new: &EnvironmentProtectionRules,
        shown: impl Fn(&str) -> String,
    ) -> Vec<String> {
        let list = |r| {
            Judged::new(r, |a| NamedApprover {
                id: a.to_string(),
                shown: shown(a),
            })
        };
        protection_loosenings(&list(old), &list(new))
            .into_iter()
            .map(|l| l.what)
            .collect()
    }

    /// ADR-0098 §6: with a group in the list, a count is judged by the least
    /// number of different people who can release the gate, and setting one
    /// always asks. Judged on ids: a group that reads like a person, or like
    /// another group, is not that person or group.
    #[test]
    fn a_count_beside_a_group_is_judged_by_people() {
        let shown = |a: &str| match a {
            "~g1" | "~g2" => "platform".to_string(),
            a => a.to_string(),
        };
        let check = |old: (&[&str], _), new: (&[&str], _)| {
            judged(&rules(old.0, old.1), &rules(new.0, new.1), shown)
        };
        let (a_g, g_g) = (&["a", "~g1"][..], &["~g1", "~g2"][..]);
        // `a` alone meets both entries when they are in the group.
        for list in [a_g, g_g] {
            assert_eq!(
                check((list, Some(2)), (list, None)),
                vec!["lowers how many people must approve from 2 to 1"]
            );
        }
        // Two people of one group make up a count of 2.
        assert_eq!(
            check((g_g, None), (g_g, Some(2))),
            vec![
                "no longer needs an approval for each of `platform`, `platform`: any 2 of the \
                 approvers' people are enough"
            ]
        );
        assert_eq!(
            check((&["a", "b", "~g1"], None), (&["a", "b", "~g1"], Some(1))),
            vec!["lowers how many people must approve from 2 to 1"]
        );
        assert!(check((a_g, Some(1)), (a_g, Some(3))).is_empty());
        assert!(check((&["a"], None), (a_g, None)).is_empty());
        assert_eq!(
            check((&["a", "b"], None), (&["~g1"], None)),
            vec!["removes approver `a`", "removes approver `b`"]
        );
        // Two groups with one name: swapping one for the other is a change.
        assert_eq!(
            check((&["~g1"], None), (&["~g2"], None)),
            vec!["removes approver `platform`"]
        );
        assert_eq!(
            check((&["~g1"], Some(1)), (g_g, Some(1))),
            vec!["adds approver `platform`, and only 1 of the approvers must approve"]
        );
    }
}
