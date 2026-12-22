//! ADR-0073 §3: which Environment governance edits loosen it. Unit cases for
//! each rule (E1, E2, E4; E3 went with deployment sources in ADR-0074), and
//! properties: tightening is never flagged, and
//! dropping an approver or adding an uncovered glob always is.

use proptest::prelude::*;
use scarab_project::{
    glob_subsumes, EnvironmentGovernanceChange, EnvironmentProjectEligibility,
    EnvironmentProjectOverlay, EnvironmentProjectPrivilegeGrant, EnvironmentProtectionRules,
    ImageGrant, Loosening, NewEnvironmentProjectEligibility,
};

// Each rule, as the loosenings of the change that replaces `old` with `new`.

fn protection_loosenings(
    old: &EnvironmentProtectionRules,
    new: &EnvironmentProtectionRules,
) -> Vec<Loosening> {
    EnvironmentGovernanceChange::Baseline {
        org: "acme",
        environment: "prod",
        rules: new,
        expected: Some(old),
    }
    .loosenings()
}

fn overlay_loosenings(
    old: Option<&EnvironmentProjectOverlay>,
    new: &EnvironmentProjectOverlay,
) -> Vec<Loosening> {
    EnvironmentGovernanceChange::ProjectOverlay {
        overlay: new,
        expected: Some(old),
    }
    .loosenings()
}

fn eligibility_loosenings(
    old: &EnvironmentProjectEligibility,
    new: &EnvironmentProjectEligibility,
) -> Vec<Loosening> {
    EnvironmentGovernanceChange::Eligibility {
        org: "acme",
        environment: "prod",
        eligibility: &NewEnvironmentProjectEligibility::parse(new.clone())
            .expect("a list the write rules admit"),
        expected: Some(old),
    }
    .loosenings()
}

fn privilege_grant_loosenings(
    old: Option<&EnvironmentProjectPrivilegeGrant>,
    new: &EnvironmentProjectPrivilegeGrant,
) -> Vec<Loosening> {
    EnvironmentGovernanceChange::ProjectPrivilegeGrant {
        grant: new,
        expected: Some(old),
    }
    .loosenings()
}

/// A change that expects nothing was judged against nothing: it counts as a
/// loosening, whatever it writes.
#[test]
fn a_change_that_expects_nothing_counts_as_a_loosening() {
    let strict = rules(&["amy"], &["main"]);
    assert!(!EnvironmentGovernanceChange::Baseline {
        org: "acme",
        environment: "prod",
        rules: &strict,
        expected: None,
    }
    .loosenings()
    .is_empty());
    assert!(!EnvironmentGovernanceChange::ProjectOverlay {
        overlay: &overlay(strict.clone()),
        expected: None,
    }
    .loosenings()
    .is_empty());
}

/// Approvers are named as `shown` gives them, and compared by id.
#[test]
fn loosenings_name_approvers_as_they_are_shown() {
    let change = EnvironmentGovernanceChange::Baseline {
        org: "acme",
        environment: "prod",
        rules: &rules(&["u-1"], &[]),
        expected: Some(&rules(&["u-1", "u-2"], &[])),
    };
    let handles = |id: &str| scarab_project::NamedApprover {
        id: id.to_string(),
        shown: format!("github:{id}"),
    };
    assert_eq!(
        whats(change.loosenings_naming_approvers(handles)),
        vec!["removes approver `github:u-2`"]
    );
    assert_eq!(whats(change.loosenings()), vec!["removes approver `u-2`"]);
}

fn rules(approvers: &[&str], refs: &[&str]) -> EnvironmentProtectionRules {
    EnvironmentProtectionRules {
        approvers: approvers.iter().map(|s| s.to_string()).collect(),
        allowed_refs: refs.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

fn whats(l: Vec<Loosening>) -> Vec<String> {
    l.into_iter().map(|l| l.what).collect()
}

fn projects(p: &[&str]) -> EnvironmentProjectEligibility {
    EnvironmentProjectEligibility::Projects(p.iter().map(|s| s.to_string()).collect())
}

fn image(digest: &str, privileged: bool, caps: &[&str]) -> ImageGrant {
    ImageGrant {
        image_digest: digest.into(),
        privileged,
        capabilities: caps.iter().map(|s| s.to_string()).collect(),
    }
}

fn grant(images: Vec<ImageGrant>, permit_k8s_overlay: bool) -> EnvironmentProjectPrivilegeGrant {
    EnvironmentProjectPrivilegeGrant {
        org: "acme".into(),
        environment: "prod".into(),
        project: "web".into(),
        privileged_images: images,
        permit_k8s_overlay,
    }
}

fn overlay(rules: EnvironmentProtectionRules) -> EnvironmentProjectOverlay {
    EnvironmentProjectOverlay {
        org: "acme".into(),
        environment: "prod".into(),
        project: "web".into(),
        rules,
    }
}

// --- E1: protection ---------------------------------------------------------

#[test]
fn approvers_loosen_only_by_removal() {
    assert_eq!(
        whats(protection_loosenings(
            &rules(&["amy", "bob"], &[]),
            &rules(&["bob"], &[])
        )),
        vec!["removes approver `amy`"]
    );
    assert!(protection_loosenings(&rules(&["bob"], &[]), &rules(&["bob", "cat"], &[])).is_empty());
}

#[test]
fn allowed_refs_loosen_by_widening_or_clearing() {
    // main → refs/heads/* widens.
    assert_eq!(
        whats(protection_loosenings(
            &rules(&[], &["refs/heads/main"]),
            &rules(&[], &["refs/heads/*"])
        )),
        vec!["widens allowed refs: `refs/heads/*`"]
    );
    // * → main narrows.
    assert!(
        protection_loosenings(&rules(&[], &["*"]), &rules(&[], &["refs/heads/main"])).is_empty()
    );
    // Clearing a restricted list allows any ref.
    assert_eq!(
        whats(protection_loosenings(
            &rules(&[], &["refs/heads/main"]),
            &rules(&[], &[])
        )),
        vec!["allows any ref"]
    );
    // From unrestricted, every list is a tightening.
    assert!(protection_loosenings(&rules(&[], &[]), &rules(&[], &["refs/tags/*"])).is_empty());
    // A sibling glob is not covered.
    assert_eq!(
        whats(protection_loosenings(
            &rules(&[], &["refs/heads/main"]),
            &rules(&[], &["refs/heads/main", "refs/tags/*"])
        )),
        vec!["widens allowed refs: `refs/tags/*`"]
    );
}

#[test]
fn timer_and_reason_loosen_one_way() {
    let base = EnvironmentProtectionRules {
        wait_timer_s: 60,
        require_reason: true,
        ..Default::default()
    };
    let looser = EnvironmentProtectionRules {
        wait_timer_s: 30,
        require_reason: false,
        ..Default::default()
    };
    assert_eq!(protection_loosenings(&base, &looser).len(), 2);
    assert!(
        protection_loosenings(&looser, &base).is_empty(),
        "the reverse tightens"
    );
    assert!(protection_loosenings(&base, &base).is_empty());
}

#[test]
fn an_overlay_loosens_against_the_old_overlay_or_the_default() {
    // Creating an overlay never loosens: none reads as the permissive default.
    assert!(overlay_loosenings(None, &overlay(rules(&["amy"], &["main"]))).is_empty());
    let old = overlay(rules(&["amy"], &[]));
    assert_eq!(
        whats(overlay_loosenings(Some(&old), &overlay(rules(&[], &[])))),
        vec!["removes approver `amy`"]
    );
    assert!(overlay_loosenings(Some(&old), &overlay(rules(&["amy"], &[]))).is_empty());
}

// --- E2: eligibility -------------------------------------------------------

#[test]
fn eligibility_loosens_by_opening_up() {
    use EnvironmentProjectEligibility::AllProjects;
    assert!(eligibility_loosenings(&AllProjects, &projects(&["web"])).is_empty());
    assert_eq!(
        whats(eligibility_loosenings(&projects(&["web"]), &AllProjects)),
        vec!["admits every project"]
    );
    assert_eq!(
        whats(eligibility_loosenings(
            &projects(&["web"]),
            &projects(&["web", "api"])
        )),
        vec!["admits projects matching `api`"]
    );
    assert!(eligibility_loosenings(&projects(&["web-*"]), &projects(&["web-a"])).is_empty());
    assert!(eligibility_loosenings(&projects(&["web", "api"]), &projects(&[])).is_empty());
    // Patterns match ignoring ASCII case: changing only the case widens
    // nothing.
    assert!(eligibility_loosenings(&projects(&["Web-*"]), &projects(&["web-A"])).is_empty());
}

// --- E4: privilege grants --------------------------------------------------

#[test]
fn a_grant_loosens_by_digest_privilege_capability_or_overlay() {
    let old = grant(vec![image("sha256:a", false, &["NET_ADMIN"])], false);
    assert_eq!(
        whats(privilege_grant_loosenings(
            Some(&old),
            &grant(
                vec![
                    image("sha256:a", true, &["NET_ADMIN", "SYS_ADMIN"]),
                    image("sha256:b", false, &[]),
                ],
                true,
            )
        )),
        vec![
            "lets image `sha256:a` run privileged",
            "lets image `sha256:a` add capability `SYS_ADMIN`",
            "grants image `sha256:b`",
            "permits a raw k8s_overlay",
        ]
    );
    // Dropping a digest, a capability or `privileged` tightens.
    let wide = grant(
        vec![
            image("sha256:a", true, &["NET_ADMIN"]),
            image("sha256:b", false, &[]),
        ],
        true,
    );
    assert!(privilege_grant_loosenings(
        Some(&wide),
        &grant(vec![image("sha256:a", false, &[])], false)
    )
    .is_empty());
    // An empty, overlay-less grant where there was none loosens nothing.
    assert!(privilege_grant_loosenings(None, &grant(vec![], false)).is_empty());
    assert_eq!(
        privilege_grant_loosenings(None, &grant(vec![], true)).len(),
        1
    );
}

// --- properties -------------------------------------------------------------

/// Globs over a small alphabet that never START with `*`, `z` or `/`, so a
/// pattern beginning with `z` is provably outside every one of them.
fn anchored_glob() -> impl Strategy<Value = String> {
    "[abc][abc/*]{0,6}"
}

/// A narrowing of `pattern`: each `*` kept or replaced by a literal run.
fn narrow(pattern: &str, fills: &[String]) -> String {
    let mut out = String::new();
    let mut fills = fills.iter().cycle();
    for c in pattern.chars() {
        if c == '*' {
            match fills.next() {
                Some(f) if f.as_str() != "*" => out.push_str(f),
                _ => out.push('*'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn names() -> impl Strategy<Value = Vec<String>> {
    prop::collection::btree_set("[a-e]{1,3}", 0..5).prop_map(|s| s.into_iter().collect())
}

proptest! {
    /// Containment is sound: whatever an inner `*` stands for, every name the
    /// inner glob matches is matched by an outer glob that subsumes it.
    #[test]
    fn subsumption_is_sound(
        outer in "[ab*]{0,5}",
        inner in "[ab*]{0,5}",
        fills in prop::collection::vec("[ab]{0,3}", 1..4),
    ) {
        if glob_subsumes(&outer, &inner) {
            let instance = narrow(&inner, &fills).replace('*', "");
            let eligibility = EnvironmentProjectEligibility::Projects(vec![outer.clone()]);
            prop_assert!(
                eligibility.admits(&instance),
                "`{outer}` subsumes `{inner}` but not its instance `{instance}`"
            );
        }
    }

    /// Adding approvers (keeping every old one) never loosens.
    #[test]
    fn a_superset_of_approvers_is_never_flagged(old in names(), extra in names()) {
        let mut new = old.clone();
        new.extend(extra);
        let o = EnvironmentProtectionRules { approvers: old, ..Default::default() };
        let n = EnvironmentProtectionRules { approvers: new, ..Default::default() };
        prop_assert!(protection_loosenings(&o, &n).is_empty());
    }

    /// Dropping any approver is always flagged, by name.
    #[test]
    fn dropping_any_approver_is_always_flagged(
        old in names().prop_filter("non-empty", |v| !v.is_empty()),
        pick in any::<prop::sample::Index>(),
    ) {
        let dropped = old[pick.index(old.len())].clone();
        let new: Vec<String> = old.iter().filter(|a| **a != dropped).cloned().collect();
        let o = EnvironmentProtectionRules { approvers: old, ..Default::default() };
        let n = EnvironmentProtectionRules { approvers: new, ..Default::default() };
        let flagged = whats(protection_loosenings(&o, &n));
        prop_assert!(flagged.contains(&format!("removes approver `{dropped}`")), "{flagged:?}");
    }

    /// Allowed refs that are each a narrowing of an old one never loosen.
    #[test]
    fn subsumed_refs_are_never_flagged(
        old in prop::collection::vec(anchored_glob(), 1..4),
        picks in prop::collection::vec(any::<prop::sample::Index>(), 1..4),
        fills in prop::collection::vec("[abc/]{0,3}|\\*", 1..4),
    ) {
        let new: Vec<String> = picks.iter().map(|p| narrow(&old[p.index(old.len())], &fills)).collect();
        let o = EnvironmentProtectionRules { allowed_refs: old, ..Default::default() };
        let n = EnvironmentProtectionRules { allowed_refs: new, ..Default::default() };
        prop_assert!(protection_loosenings(&o, &n).is_empty());
    }

    /// A ref glob no old glob can cover is always flagged.
    #[test]
    fn an_unsubsumed_glob_is_always_flagged(
        old in prop::collection::vec(anchored_glob(), 1..4),
        tail in "[abc/*]{0,6}",
    ) {
        let added = format!("z{tail}");
        let mut new = old.clone();
        new.push(added.clone());
        let o = EnvironmentProtectionRules { allowed_refs: old, ..Default::default() };
        let n = EnvironmentProtectionRules { allowed_refs: new, ..Default::default() };
        let flagged = whats(protection_loosenings(&o, &n));
        prop_assert!(flagged.contains(&format!("widens allowed refs: `{added}`")), "{flagged:?}");
    }

    /// Narrower eligibility — a subset of narrowed patterns, from a list or
    /// from every Project — never loosens; adding an uncovered pattern does.
    #[test]
    fn narrower_eligibility_is_never_flagged(
        old in prop::collection::vec(anchored_glob(), 1..4),
        picks in prop::collection::vec(any::<prop::sample::Index>(), 0..4),
        fills in prop::collection::vec("[abc/]{0,3}|\\*", 1..4),
        tail in "[abc*]{0,4}",
    ) {
        let mut new: Vec<String> = picks.iter().map(|p| narrow(&old[p.index(old.len())], &fills)).collect();
        // A write lists each pattern once.
        new.sort();
        new.dedup();
        let o = EnvironmentProjectEligibility::Projects(old.clone());
        let n = EnvironmentProjectEligibility::Projects(new.clone());
        prop_assert!(eligibility_loosenings(&o, &n).is_empty());
        prop_assert!(eligibility_loosenings(&EnvironmentProjectEligibility::AllProjects, &n).is_empty());

        let mut wider = new;
        wider.push(format!("z{tail}"));
        prop_assert_eq!(
            eligibility_loosenings(&o, &EnvironmentProjectEligibility::Projects(wider)).len(),
            1
        );
    }

    /// Removing digests, capabilities, `privileged` or the overlay
    /// permission never loosens a grant.
    #[test]
    fn a_removed_grant_is_never_flagged(
        old in prop::collection::vec(
            ("sha256:[a-d]", any::<bool>(), prop::collection::vec("[A-D]", 0..3)),
            0..5,
        ),
        keep in prop::collection::vec(any::<bool>(), 5),
        keep_caps in any::<bool>(),
        keep_privileged in any::<bool>(),
        permit in any::<bool>(),
        keep_permit in any::<bool>(),
    ) {
        let old_images: Vec<ImageGrant> = old
            .iter()
            .map(|(d, p, c)| ImageGrant { image_digest: d.clone(), privileged: *p, capabilities: c.clone() })
            .collect();
        let new_images: Vec<ImageGrant> = old_images
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(i, _)| ImageGrant {
                image_digest: i.image_digest.clone(),
                privileged: i.privileged && keep_privileged,
                capabilities: if keep_caps { i.capabilities.clone() } else { Vec::new() },
            })
            .collect();
        let o = grant(old_images, permit);
        let n = grant(new_images, permit && keep_permit);
        prop_assert!(privilege_grant_loosenings(Some(&o), &n).is_empty());
    }
}
