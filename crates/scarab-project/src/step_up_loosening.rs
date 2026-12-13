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

use crate::{
    glob_match, EnvironmentGovernanceChange, EnvironmentProjectEligibility,
    EnvironmentProjectPrivilegeGrant, EnvironmentProtectionRules, ReplaceWaitingRuns,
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

impl EnvironmentGovernanceChange<'_> {
    /// How the change loosens what it expects to replace, naming each
    /// approver by its stored id. See
    /// [`loosenings_naming_approvers`](Self::loosenings_naming_approvers).
    pub fn loosenings(&self) -> Vec<Loosening> {
        self.loosenings_naming_approvers(<[String]>::to_vec)
    }

    /// How the change loosens what it expects to replace: one [`Loosening`]
    /// per way, empty when it tightens or changes nothing that matters.
    ///
    /// `shown` turns a list of approvers into what a person reads for each
    /// (their handles), in the same order, so the words name people as they
    /// are typed. It must keep distinct approvers distinct, or the judgement
    /// differs from the one over ids.
    ///
    /// A change that expects nothing was judged against nothing, so it
    /// counts as a loosening.
    pub fn loosenings_naming_approvers(
        &self,
        shown: impl Fn(&[String]) -> Vec<String>,
    ) -> Vec<Loosening> {
        let readable = |rules: &EnvironmentProtectionRules| EnvironmentProtectionRules {
            approvers: shown(&rules.approvers),
            ..rules.clone()
        };
        let unread = || vec![Loosening::new("replaces what is stored without reading it")];
        match *self {
            Self::Baseline {
                rules, expected, ..
            } => match expected {
                Some(old) => protection_loosenings(&readable(old), &readable(rules)),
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
                Some(old) => overlay_loosenings(
                    old.map(|o| readable(&o.rules)).as_ref(),
                    &readable(&overlay.rules),
                ),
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
///   gate the Environment adds. Switching between adding a gate and
///   refusing the Run is never one: both keep the authority behind an
///   approval. Letting a newer Run replace waiting Runs (ADR-0092 §3) is
///   one.
fn protection_loosenings(
    old: &EnvironmentProtectionRules,
    new: &EnvironmentProtectionRules,
) -> Vec<Loosening> {
    let mut out = Vec::new();
    for a in &old.approvers {
        if !new.approvers.contains(a) {
            out.push(Loosening::new(format!("removes approver `{a}`")));
        }
    }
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
    out.extend(approval_gate_loosenings(old, new));
    out
}

/// The approval-gate part of [`protection_loosenings`].
fn approval_gate_loosenings(
    old: &EnvironmentProtectionRules,
    new: &EnvironmentProtectionRules,
) -> Vec<Loosening> {
    let (o, n) = (&old.approval_gate, &new.approval_gate);
    let mut out = Vec::new();
    // `None` requires every approver of its own list.
    let required = |r: &EnvironmentProtectionRules| {
        r.approval_gate
            .required_approvals
            .map_or(r.approvers.len(), |n| n as usize)
    };
    if o.required_approvals != n.required_approvals && required(new) < required(old) {
        out.push(Loosening::new(format!(
            "lowers the approvals an approval gate needs from {} to {}",
            required(old),
            required(new)
        )));
    }
    // With a count, an added approver is one more principal who can make up
    // that count, not one more who must approve.
    if let Some(count) = n.required_approvals {
        for a in &new.approvers {
            if !old.approvers.contains(a) {
                out.push(Loosening::new(format!(
                    "adds approver `{a}`, and only {count} of the approvers must approve"
                )));
            }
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
    out
}

/// E1 for one Project's overlay: the protection rules as above (no overlay
/// yet reads as the permissive default, so creating one never loosens).
fn overlay_loosenings(
    old: Option<&EnvironmentProtectionRules>,
    new: &EnvironmentProtectionRules,
) -> Vec<Loosening> {
    let default_rules = EnvironmentProtectionRules::default();
    protection_loosenings(old.unwrap_or(&default_rules), new)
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
        let added = |old, new| {
            protection_loosenings(&old, &new)
                .into_iter()
                .map(|l| l.what)
                .collect::<Vec<_>>()
        };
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
}
