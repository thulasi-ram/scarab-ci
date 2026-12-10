//! The org-level Environment's **governance model** and its **pure
//! resolution** (ADR-0071 §2, §3, §8, §10): the baseline protection rules an
//! Environment's admin sets, the per-Project tighten-only overlay, which
//! Projects are eligible at all, the per-Project privilege grant, and the one
//! function that folds a baseline and an overlay into the rules admission
//! enforces ([`effective_protection`]).
//!
//! This is what **admission reads**: the server resolves a Deploy Run's
//! [`DeployGovernance`] through an [`EnvironmentGovernanceStore`] (one
//! consistent read), refuses an unknown Environment or an ineligible Project
//! before the Run exists, and enforces [`EffectiveProtection`] and the
//! Project's [`EnvironmentProjectPrivilegeGrant`].
//!
//! [`OrgEnvironment`]: crate::OrgEnvironment

use async_trait::async_trait;

use crate::{
    admit_grants_against_whitelist, glob_match, AdmittedGrants, ApprovalGateRules, EnvironmentId,
    EnvironmentProjectEligibility, EnvironmentProtectionRules, GrantRequest, ImageGrant,
    NewEnvironmentProjectEligibility, NewOrgEnvironmentName, OrgEnvironment,
    OrgEnvironmentDisplayName, OrgEnvironmentError,
};

/// What [`EnvironmentGovernanceStore::delete_environment_cascade`] deleted
/// with the Environment: the Projects whose overlay and whose privilege
/// grant went, each sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvironmentCascadeDeletion {
    pub overlays: Vec<String>,
    pub privilege_grants: Vec<String>,
}

/// One Project's **tighten-only** overlay over one Environment's baseline
/// (ADR-0071 §3). Keyed by `(org, environment, project)`; how it combines
/// with the baseline is [`effective_protection`]'s alone, and no merge it
/// performs can loosen the baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentProjectOverlay {
    pub org: String,
    /// The org-level Environment's name (exact, case-sensitive).
    pub environment: String,
    /// The Project's name — its repo's forge name (1:1 in v1).
    pub project: String,
    pub rules: EnvironmentProtectionRules,
}

/// The privileges **one Project** holds **within one Environment** (ADR-0071
/// §8): the ADR-0039 image-digest whitelist and the ADR-0055 raw
/// `k8s_overlay` permission. Granted per Project, never to the Environment as
/// a whole, so merging per-repo Environments into one never widens anyone's
/// privileges — and never merged with the baseline or an overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentProjectPrivilegeGrant {
    pub org: String,
    pub environment: String,
    pub project: String,
    pub privileged_images: Vec<ImageGrant>,
    pub permit_k8s_overlay: bool,
}

impl EnvironmentProjectPrivilegeGrant {
    /// The ADR-0039 grant decision for a step of a Deploy Run that admission
    /// has already governed by an Environment, given the Project's grant
    /// there, if any, against the grant's whitelist (see
    /// `admit_grants_against_whitelist` for the rules). `None` decides as an
    /// empty whitelist: self-service `run-as-root` only, every governed grant
    /// refused. (No Environment at all is the caller's
    /// separate "governed grants require a target Environment" refusal.)
    pub fn admit_grants(
        grant: Option<&Self>,
        req: &GrantRequest,
        image: &str,
        locked_out: bool,
    ) -> Result<AdmittedGrants, Vec<String>> {
        let whitelist = grant.map_or(&[][..], |g| &g.privileged_images[..]);
        admit_grants_against_whitelist(whitelist, req, image, locked_out)
    }

    /// Whether a step may set a raw `k8s_overlay` (ADR-0055): only under a
    /// grant that permits it — **fail-closed**, so no grant means no.
    pub fn permits_k8s_overlay(grant: Option<&Self>) -> bool {
        grant.is_some_and(|g| g.permit_k8s_overlay)
    }
}

/// The allowed-refs rule after a merge: one list **per source layer**
/// (baseline, then overlay), and a ref is allowed only if **every** layer
/// allows it — an empty layer allowing any ref (ADR-0071 §3).
///
/// Kept as layers and never collapsed into one list, because the obvious
/// collapse — intersecting the lists — fails open: baseline
/// `[refs/heads/main]` and overlay `[refs/tags/*]` intersect to `[]`, which
/// reads as "any ref" when the truth is "no ref".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedRefConstraint(Vec<Vec<String>>);

impl AllowedRefConstraint {
    /// A constraint over these layers, in source order.
    pub fn from_layers(layers: impl IntoIterator<Item = Vec<String>>) -> Self {
        Self(layers.into_iter().collect())
    }

    /// The layers as given, for showing a user which layer said what.
    pub fn layers(&self) -> &[Vec<String>] {
        &self.0
    }

    /// Whether `git_ref` matches every non-empty layer.
    pub fn allows(&self, git_ref: &str) -> bool {
        self.0
            .iter()
            .all(|layer| layer.is_empty() || layer.iter().any(|p| glob_match(p, git_ref)))
    }

    /// No layer restricts refs at all.
    pub fn is_unrestricted(&self) -> bool {
        self.0.iter().all(Vec::is_empty)
    }
}

/// The rules admission enforces for **one Project's** Deploy Runs into **one
/// Environment**: its baseline merged with that Project's overlay, if any.
/// Only [`effective_protection`] builds one. Privileges are deliberately
/// absent — they are the Project's [`EnvironmentProjectPrivilegeGrant`]
/// alone, never merged (ADR-0071 §8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveProtection {
    /// Every baseline approver, then every overlay approver not already
    /// listed. Who must approve is [`EffectiveProtection::approval_violations`]'s.
    pub approvers: Vec<String>,
    /// The baseline's approvers: the pool `required_approvals` counts from.
    pub baseline_approvers: Vec<String>,
    /// The overlay's approvers: each one required, whatever the count.
    pub overlay_approvers: Vec<String>,
    pub allowed_refs: AllowedRefConstraint,
    pub wait_timer_s: u32,
    pub require_reason: bool,
    /// The baseline's approval gate settings (an overlay has none).
    pub approval_gate: ApprovalGateRules,
}

/// Fold an Environment's `baseline` and one Project's `overlay` into the rules admission enforces (ADR-0071
/// §3). Each field merges so the overlay can **only tighten**:
///
/// - **approvers**: ordered, de-duplicated union (baseline first) — both
///   layers' approvers are required.
/// - **allowed refs**: a ref must match **both** layers, an empty layer
///   matching any ([`AllowedRefConstraint`]; never a list intersection).
/// - **wait timer**: the longer.
/// - **require_reason**: either layer setting it sets it.
///
/// With no overlay the baseline applies as-is.
pub fn effective_protection(
    baseline: &EnvironmentProtectionRules,
    overlay: Option<&EnvironmentProjectOverlay>,
) -> EffectiveProtection {
    let mut approvers: Vec<String> = Vec::new();
    let overlay_rules = overlay.map(|o| &o.rules);
    let all_approvers = baseline
        .approvers
        .iter()
        .chain(overlay_rules.into_iter().flat_map(|r| &r.approvers));
    for approver in all_approvers {
        if !approvers.contains(approver) {
            approvers.push(approver.clone());
        }
    }

    let allowed_refs = AllowedRefConstraint::from_layers(
        std::iter::once(baseline.allowed_refs.clone())
            .chain(overlay_rules.map(|r| r.allowed_refs.clone())),
    );

    let (wait_timer_s, require_reason) = match overlay_rules {
        None => (baseline.wait_timer_s, baseline.require_reason),
        Some(o) => (
            baseline.wait_timer_s.max(o.wait_timer_s),
            baseline.require_reason || o.require_reason,
        ),
    };

    EffectiveProtection {
        approvers,
        baseline_approvers: baseline.approvers.clone(),
        overlay_approvers: overlay_rules
            .map(|r| r.approvers.clone())
            .unwrap_or_default(),
        allowed_refs,
        wait_timer_s,
        require_reason,
        approval_gate: baseline.approval_gate.clone(),
    }
}

/// How far an approval gate's approvals have come
/// ([`EffectiveProtection::waiting_on`]): how many count, and how many
/// release it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalProgress {
    pub counted: usize,
    pub needed: usize,
}

impl EffectiveProtection {
    /// Whether `git_ref` (a **symbolic** ref — `refs/heads/main`,
    /// `refs/tags/v1` — never a commit) may deploy here.
    pub fn ref_allowed(&self, git_ref: &str) -> bool {
        self.allowed_refs.allows(git_ref)
    }

    /// No layer restricts refs, so any ref — and an event with none — may
    /// deploy here.
    pub fn unrestricted_refs(&self) -> bool {
        self.allowed_refs.is_unrestricted()
    }

    /// Whether a Run may be created here (ADR-0037, ADR-0057 §3), checked
    /// in this order:
    ///
    /// 1. The allowed refs, given the event's symbolic ref if it has one
    ///    (`Event::protection_ref`). An event with **no** symbolic ref (cron,
    ///    comment, upstream) is admitted only where refs are unrestricted —
    ///    **fail-closed**.
    /// 2. The `require_reason` guardrail: a human dispatch (`manual`/`api`)
    ///    with no non-blank reason is refused; every other trigger is exempt.
    pub fn admit_run(
        &self,
        protection_ref: Option<&str>,
        is_human_dispatch: bool,
        has_reason: bool,
    ) -> Result<(), RunRefusal> {
        if !self.admits_protection_ref(protection_ref) {
            return Err(RunRefusal::RefNotAllowed);
        }
        self.admits_reason(is_human_dispatch, has_reason)
            .map_err(RunRefusal::ReasonRequired)
    }

    /// Whether an approval gate may release a deploy from `git_ref` carrying
    /// `approvals`, its wait having begun at `wait_began_ms` (ADR-0078 §1,
    /// §4): the ref is allowed and every required approver approved, or
    /// every violation. Released, it says when the wait timer runs out and
    /// the approver set the release is recorded with.
    pub fn release(
        &self,
        git_ref: &str,
        approvals: &[String],
        wait_began_ms: i64,
    ) -> Result<Release, Vec<String>> {
        self.admits(git_ref, approvals)?;
        let timer_s = self.effective_wait_timer_s();
        Ok(Release {
            release_at: wait_began_ms.saturating_add(i64::from(timer_s).saturating_mul(1000)),
            timer_s,
            approver_set: self.approver_set(),
        })
    }

    /// The allowed-refs check at Run creation (ADR-0037), given the event's
    /// symbolic ref if it has one (`Event::protection_ref`). An event with
    /// **no** symbolic ref (cron, comment, upstream) is admitted only where
    /// refs are unrestricted — **fail-closed**.
    pub(crate) fn admits_protection_ref(&self, protection_ref: Option<&str>) -> bool {
        match protection_ref {
            Some(git_ref) => self.ref_allowed(git_ref),
            None => self.unrestricted_refs(),
        }
    }

    /// Whether a deploy from `git_ref` carrying `approvals` may proceed: the
    /// ref is allowed and every required approver approved. Returns every
    /// violation (empty = admitted).
    pub(crate) fn admits(&self, git_ref: &str, approvals: &[String]) -> Result<(), Vec<String>> {
        let mut violations = Vec::new();
        if !self.ref_allowed(git_ref) {
            violations.push(format!("ref `{git_ref}` is not allowed to deploy here"));
        }
        violations.extend(self.approval_violations(approvals));
        if violations.is_empty() {
            Ok(())
        } else {
            Err(violations)
        }
    }

    /// How far the release's approvals have come, given `approvals`, when
    /// it still waits on `who`'s approval ([`awaits_approval_of`]); `None`
    /// when it does not. The approvals counted are those the rules count
    /// ([`approvals_counted`]), so an approval from anyone else counts for
    /// nothing.
    ///
    /// [`awaits_approval_of`]: EffectiveProtection::awaits_approval_of
    /// [`approvals_counted`]: EffectiveProtection::approvals_counted
    pub fn waiting_on(&self, approvals: &[String], who: &str) -> Option<ApprovalProgress> {
        self.awaits_approval_of(approvals, who)
            .then(|| ApprovalProgress {
                counted: self.approvals_counted(approvals),
                needed: self.approvals_needed(),
            })
    }

    /// Whether an approval from `who` can count toward these rules at all,
    /// whoever else approved: adding it to a wait nobody has approved yet
    /// meets one more of [`approval_violations`](Self::approval_violations).
    /// False for someone who is not an approver.
    pub fn counts_approval_of(&self, who: &str) -> bool {
        self.awaits_approval_of(&[], who)
    }

    /// Whether the release still waits on `who`'s approval, given
    /// `approvals`: adding it would meet one more of
    /// [`approval_violations`](Self::approval_violations). False for someone
    /// who is not an approver, who already approved, or whose approval the
    /// rules no longer need (`n` of the baseline's are in).
    fn awaits_approval_of(&self, approvals: &[String], who: &str) -> bool {
        if approvals.iter().any(|a| a == who) {
            return false;
        }
        let mut with = approvals.to_vec();
        with.push(who.to_string());
        self.approval_violations(&with) != self.approval_violations(approvals)
    }

    /// What `approvals` still lack (empty = enough). With no
    /// `required_approvals`, every approver must approve. With `n`, `n` of
    /// the baseline's approvers must, and every overlay approver as well.
    pub fn approval_violations(&self, approvals: &[String]) -> Vec<String> {
        let approved = |who: &String| approvals.iter().any(|a| a == who);
        let missing = |who: &String| format!("missing required approval from `{who}`");
        let Some(n) = self.approval_gate.required_approvals else {
            return self
                .approvers
                .iter()
                .filter(|a| !approved(a))
                .map(missing)
                .collect();
        };
        let mut violations: Vec<String> = self
            .overlay_approvers
            .iter()
            .filter(|a| !approved(a))
            .map(missing)
            .collect();
        let have = self
            .baseline_approvers
            .iter()
            .filter(|a| approved(a))
            .count();
        let need = (n as usize).min(self.baseline_approvers.len());
        if have < need {
            violations.push(format!(
                "needs {need} approval(s) from {}; has {have}",
                self.baseline_approvers
                    .iter()
                    .map(|a| format!("`{a}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        violations
    }

    /// How many people must approve before [`approval_violations`] is
    /// empty: every approver with no `required_approvals`; with `n`, every
    /// overlay approver and `n` of the baseline's (an overlay approver who
    /// is also a baseline one counts toward both). At least one: a gate
    /// with no approvers releases on the first approval.
    ///
    /// [`approval_violations`]: EffectiveProtection::approval_violations
    fn approvals_needed(&self) -> usize {
        let needed = match self.approval_gate.required_approvals {
            None => self.approvers.len(),
            Some(n) => {
                let need = (n as usize).min(self.baseline_approvers.len());
                let shared = self
                    .overlay_approvers
                    .iter()
                    .filter(|a| self.baseline_approvers.contains(a))
                    .count();
                self.overlay_approvers.len() - shared + need.max(shared)
            }
        };
        needed.max(1)
    }

    /// How many of `approvals` count toward [`approvals_needed`]: every
    /// approver's with no `required_approvals`; with `n`, each overlay
    /// approver's, and the baseline's up to the `n` the rules need. Equals
    /// [`approvals_needed`] exactly when
    /// [`approval_violations`](Self::approval_violations) is empty (with at
    /// least one approver).
    ///
    /// [`approvals_needed`]: EffectiveProtection::approvals_needed
    fn approvals_counted(&self, approvals: &[String]) -> usize {
        let approved = |who: &&String| approvals.iter().any(|a| a == *who);
        let Some(n) = self.approval_gate.required_approvals else {
            return self.approvers.iter().filter(approved).count();
        };
        let shared = |a: &&String| self.baseline_approvers.contains(a);
        let need = (n as usize).min(self.baseline_approvers.len());
        let shared_count = self.overlay_approvers.iter().filter(shared).count();
        let overlay_approved = self.overlay_approvers.iter().filter(approved).count();
        let baseline_only_approved = self
            .baseline_approvers
            .iter()
            .filter(|a| approved(a) && !self.overlay_approvers.contains(a))
            .count();
        overlay_approved + baseline_only_approved.min(need.max(shared_count) - shared_count)
    }

    /// The wait timer that applies: none without approvers (ADR-0078 §4).
    fn effective_wait_timer_s(&self) -> u32 {
        if self.approvers.is_empty() {
            0
        } else {
            self.wait_timer_s
        }
    }

    /// The approver set an Environment approval gate's release is recorded
    /// with, and every launch compares against: the approvers, sorted, and
    /// how many of the baseline's are required.
    pub fn approver_set(&self) -> (Vec<String>, Option<u32>) {
        let mut approvers = self.approvers.clone();
        approvers.sort();
        (approvers, self.approval_gate.required_approvals)
    }

    /// The `require_reason` guardrail (ADR-0057 §3): a human dispatch
    /// (`manual`/`api`) with no non-blank reason is blocked; every other
    /// trigger is exempt.
    pub(crate) fn admits_reason(
        &self,
        is_human_dispatch: bool,
        has_reason: bool,
    ) -> Result<(), Vec<String>> {
        if self.require_reason && is_human_dispatch && !has_reason {
            Err(vec![
                "a reason is required to dispatch a run into this environment".to_string(),
            ])
        } else {
            Ok(())
        }
    }
}

/// Why [`EffectiveProtection::admit_run`] refused a Run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunRefusal {
    /// The event's ref may not deploy here.
    RefNotAllowed,
    /// A human dispatch carried no reason; the violations say so.
    ReasonRequired(Vec<String>),
}

/// An approval gate's release, from [`EffectiveProtection::release`].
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

/// Everything admission needs to decide one Project's Deploy Run into one
/// Environment (ADR-0071 §2, §3, §8), read **together** by
/// [`EnvironmentGovernanceStore::deploy_governance`] so one decision never
/// pairs, say, an old eligibility list with a new overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployGovernance {
    /// The Environment, with its baseline and eligibility.
    pub environment: OrgEnvironment,
    /// Whether the Environment's [`EnvironmentProjectEligibility`] admits the
    /// Project this was read for. Computed by [`DeployGovernance::new`] from
    /// `environment.eligibility`, so every store decides eligibility with the
    /// one glob matcher rather than its own query.
    pub eligible: bool,
    /// The Project's tighten-only overlay, if it has one.
    pub overlay: Option<EnvironmentProjectOverlay>,
    /// The Project's privilege grant there, if it has one.
    pub privilege_grant: Option<EnvironmentProjectPrivilegeGrant>,
}

impl DeployGovernance {
    /// The governance of `project`'s Deploy Runs into `environment`.
    pub fn new(
        environment: OrgEnvironment,
        project: &str,
        overlay: Option<EnvironmentProjectOverlay>,
        privilege_grant: Option<EnvironmentProjectPrivilegeGrant>,
    ) -> Self {
        let eligible = environment.eligibility.admits(project);
        Self {
            environment,
            eligible,
            overlay,
            privilege_grant,
        }
    }

    /// The rules admission enforces: the baseline merged with the overlay.
    pub fn effective_protection(&self) -> EffectiveProtection {
        effective_protection(&self.environment.protection, self.overlay.as_ref())
    }
}

/// One Project's standing within one Environment, as the Environment's admin
/// reviews it: whether it is eligible, and the overlay and privilege grant
/// it holds there, if any (ADR-0071 §2, §3, §8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentProjectRecord {
    pub project: String,
    /// Whether the Environment's eligibility admits the Project now. A
    /// Project made ineligible keeps its overlay and grant, so `false`
    /// appears here.
    pub eligible: bool,
    pub overlay: Option<EnvironmentProjectOverlay>,
    pub privilege_grant: Option<EnvironmentProjectPrivilegeGrant>,
}

impl EnvironmentProjectRecord {
    /// One record per Project holding an overlay or a grant in
    /// `environment`, by Project name compared as
    /// [`project_name_key`](scarab_forge::project_name_key) does (an overlay
    /// stored as `web-api` and a grant as `Web-API` are one Project's, shown
    /// under the overlay's spelling), eligibility decided by the
    /// Environment's own matcher — so every store answers the same way.
    pub fn collect(
        environment: &OrgEnvironment,
        overlays: impl IntoIterator<Item = EnvironmentProjectOverlay>,
        grants: impl IntoIterator<Item = EnvironmentProjectPrivilegeGrant>,
    ) -> Vec<Self> {
        let mut records: std::collections::BTreeMap<String, Self> =
            std::collections::BTreeMap::new();
        fn record<'a>(
            records: &'a mut std::collections::BTreeMap<String, EnvironmentProjectRecord>,
            environment: &OrgEnvironment,
            project: &str,
        ) -> &'a mut EnvironmentProjectRecord {
            records
                .entry(scarab_forge::project_name_key(project))
                .or_insert_with(|| EnvironmentProjectRecord {
                    project: project.to_string(),
                    eligible: environment.eligibility.admits(project),
                    overlay: None,
                    privilege_grant: None,
                })
        }
        for overlay in overlays {
            let project = overlay.project.clone();
            record(&mut records, environment, &project).overlay = Some(overlay);
        }
        for grant in grants {
            let project = grant.project.clone();
            record(&mut records, environment, &project).privilege_grant = Some(grant);
        }
        records.into_values().collect()
    }
}

/// An exclusive claim on one Environment name in one org, from
/// [`EnvironmentGovernanceStore::claim_environment_name`]. It holds whatever
/// the store needs to keep the claim (a Postgres transaction holding an
/// advisory lock, a set entry).
///
/// [`release`](Self::release) frees the claim and returns once another
/// claim on the name can succeed. Dropping it also frees the claim, but a
/// store may finish that after the drop returns: Postgres rolls a dropped
/// transaction back only when its connection goes back to the pool. A
/// request that answers while its claim is still held makes the caller's
/// next request on the name a spurious 409, so a handler releases before it
/// answers, and the drop is for a request that is abandoned.
pub struct EnvironmentNameClaim {
    /// Frees the claim. Dropping it unrun drops what it captured, which
    /// frees the claim too.
    release: Option<ReleaseClaim>,
}

type ReleaseClaim =
    Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;

impl EnvironmentNameClaim {
    /// A claim released by running `release`, which returns once the claim
    /// is free. Dropping the claim unreleased drops `release`, and what it
    /// captured must free the claim on drop.
    pub fn released_by<F, Fut>(release: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        Self {
            release: Some(Box::new(move || Box::pin(release()))),
        }
    }

    /// Free the claim. When this returns, another claim on the name
    /// succeeds.
    pub async fn release(mut self) {
        if let Some(release) = self.release.take() {
            release().await;
        }
    }
}

impl std::fmt::Debug for EnvironmentNameClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EnvironmentNameClaim")
    }
}

/// One write to an Environment's governance, with what the caller read
/// before deciding to make it (ADR-0071 §1-3, §8; ADR-0073 §3): the baseline,
/// the eligibility, or one Project's overlay or privilege grant.
///
/// `expected` is what the caller read. [`loosenings`](Self::loosenings)
/// judges the write against it, and
/// [`EnvironmentGovernanceStore::change_environment_governance`] writes only
/// while it is still what is stored, so the value a write was judged against
/// and the value it replaces are the same one. `None` expects nothing: the
/// write is unconditional and was judged against nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvironmentGovernanceChange<'a> {
    /// Replace an Environment's baseline protection rules.
    Baseline {
        org: &'a str,
        environment: &'a str,
        rules: &'a EnvironmentProtectionRules,
        expected: Option<&'a EnvironmentProtectionRules>,
    },
    /// Replace which Projects may deploy into an Environment with a list
    /// the write rules already admitted
    /// ([`NewEnvironmentProjectEligibility::parse`]). `expected` is compared
    /// ignoring pattern order.
    Eligibility {
        org: &'a str,
        environment: &'a str,
        eligibility: &'a NewEnvironmentProjectEligibility,
        expected: Option<&'a EnvironmentProjectEligibility>,
    },
    /// Create or replace one Project's overlay. `Some(None)` expects the
    /// Project to hold none, `Some(Some(o))` expects `o`'s rules.
    ProjectOverlay {
        overlay: &'a EnvironmentProjectOverlay,
        expected: Option<Option<&'a EnvironmentProjectOverlay>>,
    },
    /// Create or replace one Project's privilege grant. `Some(None)` expects
    /// the Project to hold none, `Some(Some(g))` expects `g`'s whitelist and
    /// overlay permission.
    ProjectPrivilegeGrant {
        grant: &'a EnvironmentProjectPrivilegeGrant,
        expected: Option<Option<&'a EnvironmentProjectPrivilegeGrant>>,
    },
}

/// Durable store for the governance half of org-level Environments (ADR-0071
/// §2, §3, §8): baseline protection, eligibility, per-Project overlays and
/// privilege grants. The Environment itself (name, description) is the [`OrgEnvironmentStore`](crate::OrgEnvironmentStore)'s.
///
/// The baseline and the eligibility each have **their own write**, never a
/// field of the whole-Environment replace: that replace is what the c-min
/// admin form sends, and a form that knows nothing of governance must not
/// reset it to permissive (or to "no eligible Project") by omission.
///
/// Every write naming an Environment that does not exist is refused with
/// [`OrgEnvironmentError::NotFound`].
///
/// **Optimistic concurrency (ADR-0073 §3).** A write that can loosen is an
/// [`EnvironmentGovernanceChange`], which carries what the caller read
/// before deciding whether the write loosens (and so needs a step-up). The
/// store compares it in the write's own transaction: if what is stored now
/// is something else, nothing is written and the answer is
/// [`OrgEnvironmentError::Conflict`], so a concurrent change can never slip
/// a loosening past a write that was judged a tightening.
#[async_trait]
pub trait EnvironmentGovernanceStore: Send + Sync {
    /// The Environment — baseline and eligibility included — read in one
    /// consistent snapshot, with no Project lens: what a conditional
    /// governance write judges its loosenings against. `None` when the Org
    /// has no Environment by that name (exact, case-sensitive).
    async fn org_environment(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Option<OrgEnvironment>, OrgEnvironmentError>;

    /// The governance of `project`'s Deploy Runs into `environment`, read in
    /// **one consistent snapshot**; `None` when the Org has no Environment by
    /// that name (exact, case-sensitive).
    async fn deploy_governance(
        &self,
        org: &str,
        project: &str,
        environment: &str,
    ) -> Result<Option<DeployGovernance>, OrgEnvironmentError>;

    /// The governance of `project` in every Environment of `org` that it is
    /// eligible for **or** holds an overlay or grant in (a Project made
    /// ineligible keeps its overlay, and an admin must still see it), by
    /// Environment name.
    async fn project_environment_governance(
        &self,
        org: &str,
        project: &str,
    ) -> Result<Vec<DeployGovernance>, OrgEnvironmentError>;

    /// Make `change`, stamped `updated_by` at `updated_at`. Refused with
    /// [`OrgEnvironmentError::Conflict`], nothing written, unless what is
    /// stored is what the change expects (when it expects anything).
    ///
    /// A new overlay (`expected: Some(None)`) is also refused with
    /// `Conflict` when the Environment does not admit the Project, checked
    /// in the same write so a concurrent withdrawal of eligibility cannot
    /// slip between the check and the insert. An unconditional overlay
    /// write does not check.
    ///
    /// Returns the Environment as stored for a baseline or eligibility
    /// change, and `None` for a Project's overlay or privilege grant, which
    /// does not read the Environment.
    async fn change_environment_governance(
        &self,
        change: EnvironmentGovernanceChange<'_>,
        updated_by: &str,
        updated_at: i64,
    ) -> Result<Option<OrgEnvironment>, OrgEnvironmentError>;

    /// Remove one Project's overlay. `false` if there was none.
    async fn delete_environment_project_overlay(
        &self,
        org: &str,
        environment: &str,
        project: &str,
    ) -> Result<bool, OrgEnvironmentError>;

    /// Remove one Project's privilege grant. `false` if there was none.
    async fn delete_environment_project_privilege_grant(
        &self,
        org: &str,
        environment: &str,
        project: &str,
    ) -> Result<bool, OrgEnvironmentError>;

    /// Claim Environment name `name` in `org` for one Duplicate, which writes
    /// to the secret store first and creates the Environment after (the two
    /// cannot share a transaction). While the claim is held, a second claim
    /// on the same name answers `None`, so two Duplicates to one name never
    /// both write secrets under it and one's cleanup never deletes what the
    /// other's Environment relies on. Dropping the claim releases it,
    /// whether the Duplicate succeeded, failed or was abandoned.
    ///
    /// The claim excludes other claims only. The server's create of an
    /// Environment takes it too, so a create and a Duplicate to one name
    /// exclude each other; a caller that writes the store without it can
    /// still take the name, which [`duplicate_environment`](Self::duplicate_environment)
    /// answers with [`OrgEnvironmentError::Conflict`].
    async fn claim_environment_name(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<EnvironmentNameClaim>, OrgEnvironmentError>;

    /// Create Environment `to` in `org` as a copy of `from` (git-bug
    /// d002a0c): its description, its baseline protection rules (every
    /// field), its eligibility, and every Project's overlay and privilege
    /// grant — all in **one** transaction, so a failure leaves no partial
    /// copy. The copy has the id `id`, never `from`'s: a cloud trust rule
    /// that pins `from`'s id does not trust the copy (ADR-0090). It shows
    /// `display_name` and is stamped created and updated by `updated_by` at
    /// `updated_at`. `from` is not changed.
    ///
    /// [`OrgEnvironmentError::NotFound`] when `from` does not exist;
    /// [`OrgEnvironmentError::Conflict`] when `to` already does (nothing
    /// changed either way). The name and display name passed their rules
    /// when they were parsed. Returns the copy as stored.
    #[allow(clippy::too_many_arguments)]
    async fn duplicate_environment(
        &self,
        org: &str,
        from: &str,
        to: &NewOrgEnvironmentName,
        id: &EnvironmentId,
        display_name: Option<&OrgEnvironmentDisplayName>,
        updated_by: &str,
        updated_at: i64,
    ) -> Result<OrgEnvironment, OrgEnvironmentError>;

    /// Delete Environment `environment` of `org` with its eligibility and
    /// every Project's overlay and privilege grant in it, in **one**
    /// transaction: all of them go, or none does. What an admin's explicit
    /// cascade delete asks for; a plain delete never drops an overlay or a
    /// grant. `None` when there is no such Environment (nothing changed).
    ///
    /// The Environment's secrets live in the secret store, which this store
    /// cannot share a transaction with: they are the caller's to delete.
    async fn delete_environment_cascade(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Option<EnvironmentCascadeDeletion>, OrgEnvironmentError>;

    /// Every Project holding an overlay or a privilege grant in
    /// `environment`, by Project name, with its eligibility now — what the
    /// Environment's admin reviews (and why a delete is refused).
    /// [`OrgEnvironmentError::NotFound`] if there is no such Environment.
    async fn environment_projects(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Vec<EnvironmentProjectRecord>, OrgEnvironmentError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn strings(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    fn rules(approvers: &[&str], allowed_refs: &[&str]) -> EnvironmentProtectionRules {
        EnvironmentProtectionRules {
            approvers: strings(approvers),
            allowed_refs: strings(allowed_refs),
            ..Default::default()
        }
    }

    fn overlay(rules: EnvironmentProtectionRules) -> EnvironmentProjectOverlay {
        EnvironmentProjectOverlay {
            org: "acme".into(),
            environment: "prod".into(),
            project: "payments".into(),
            rules,
        }
    }

    // --- EnvironmentProjectEligibility -----------------------------------

    #[test]
    fn an_empty_eligibility_list_admits_no_project() {
        let none = EnvironmentProjectEligibility::Projects(Vec::new());
        assert!(!none.admits("payments"));
        assert!(!none.admits(""));
        assert_eq!(EnvironmentProjectEligibility::default(), none);
    }

    #[test]
    fn eligibility_admits_listed_and_globbed_projects_only() {
        let e = EnvironmentProjectEligibility::Projects(strings(&["payments", "team-a-*"]));
        assert!(e.admits("payments"));
        assert!(e.admits("team-a-api"));
        assert!(!e.admits("checkout"));
        assert!(!e.admits("payments-v2"));
        assert!(EnvironmentProjectEligibility::AllProjects.admits("anything"));
    }

    #[test]
    fn eligibility_refuses_empty_and_duplicate_patterns() {
        for bad in [
            strings(&[""]),
            strings(&["a", "a"]),
            vec!["pay\nments".to_string()],
        ] {
            assert!(
                matches!(
                    EnvironmentProjectEligibility::Projects(bad.clone()).validate(),
                    Err(OrgEnvironmentError::Invalid(_))
                ),
                "{bad:?}"
            );
        }
        assert!(
            EnvironmentProjectEligibility::Projects(strings(&["a", "b*"]))
                .validate()
                .is_ok()
        );
        assert!(EnvironmentProjectEligibility::AllProjects
            .validate()
            .is_ok());
    }

    /// A blank pattern, a pattern of only `*`, and two patterns that differ
    /// only by edge spaces or ASCII case are refused; the `*` refusal names
    /// the all-projects setting.
    #[test]
    fn eligibility_refuses_blank_star_only_and_near_duplicate_patterns() {
        let invalid =
            |patterns: &[&str]| match EnvironmentProjectEligibility::Projects(strings(patterns))
                .validate()
            {
                Err(OrgEnvironmentError::Invalid(m)) => m,
                other => panic!("{patterns:?}: {other:?}"),
            };
        assert!(invalid(&["   "]).contains("must not be empty"));
        for star in [&["*"][..], &["**"], &["web", " * "]] {
            let m = invalid(star);
            assert!(m.contains("all_projects"), "{m}");
        }
        assert!(invalid(&["web", " web "]).contains("listed twice"));
        assert!(invalid(&["Web*", "web*"]).contains("listed twice"));
        // A `*` inside a pattern is a glob, not a request for every project.
        assert!(
            EnvironmentProjectEligibility::Projects(strings(&["*-api", "web*"]))
                .validate()
                .is_ok()
        );
    }

    /// Project names keep the forge's case, and both forges treat a
    /// repository name case-insensitively: so does eligibility.
    #[test]
    fn eligibility_matches_project_names_ignoring_ascii_case() {
        let e = EnvironmentProjectEligibility::Projects(strings(&["Web*", "api"]));
        assert!(e.admits("web-api"));
        assert!(e.admits("WEB"));
        assert!(e.admits("API"));
        assert!(!e.admits("checkout"));
    }

    #[test]
    fn eligibility_is_stored_trimmed_with_its_case() {
        let e = EnvironmentProjectEligibility::Projects(strings(&["  Web* ", "api\t"]));
        assert_eq!(
            e.normalized(),
            EnvironmentProjectEligibility::Projects(strings(&["Web*", "api"]))
        );
        assert_eq!(
            EnvironmentProjectEligibility::AllProjects.normalized(),
            EnvironmentProjectEligibility::AllProjects
        );
    }

    /// Rows written before the write rules still read and match as stored:
    /// a `*` row admits every project, an untrimmed one matches nothing it
    /// did not match before.
    #[test]
    fn eligibility_rows_written_before_the_rules_still_match() {
        assert!(EnvironmentProjectEligibility::Projects(strings(&["*"])).admits("anything"));
        let untrimmed = EnvironmentProjectEligibility::Projects(strings(&[" web"]));
        assert!(!untrimmed.admits("web"));
        assert!(untrimmed.admits(" web"));
    }

    // --- effective_protection: one example per merge rule -----------------

    #[test]
    fn no_overlay_applies_the_baseline_as_is() {
        let mut b = rules(&["alice"], &["refs/heads/main"]);
        b.wait_timer_s = 30;
        b.require_reason = true;
        let e = effective_protection(&b, None);
        assert_eq!(e.approvers, strings(&["alice"]));
        assert_eq!(e.allowed_refs.layers(), &[strings(&["refs/heads/main"])]);
        assert_eq!(e.wait_timer_s, 30);
        assert!(e.require_reason);
    }

    #[test]
    fn approvers_are_an_ordered_deduplicated_union() {
        let b = rules(&["alice", "bob", "alice"], &[]);
        let o = overlay(rules(&["carol", "bob"], &[]));
        let e = effective_protection(&b, Some(&o));
        assert_eq!(e.approvers, strings(&["alice", "bob", "carol"]));
        let approvals = strings(&["alice", "bob"]);
        let err = e.admits("refs/heads/main", &approvals).unwrap_err();
        assert_eq!(
            err,
            vec!["missing required approval from `carol`".to_string()]
        );
    }

    #[test]
    fn a_ref_must_match_both_layers_never_their_intersection() {
        // ADR-0071 §3's own counter-example: intersecting the lists gives []
        // which reads as "any ref" — the merge must instead admit nothing.
        let b = rules(&[], &["refs/heads/main"]);
        let o = overlay(rules(&[], &["refs/tags/*"]));
        let e = effective_protection(&b, Some(&o));
        for r in ["refs/heads/main", "refs/tags/v1", "refs/heads/dev", ""] {
            assert!(!e.ref_allowed(r), "{r}");
        }
        assert!(!e.unrestricted_refs());
        assert!(!e.admits_protection_ref(None));

        // Overlapping layers admit only what both admit.
        let b = rules(&[], &["refs/heads/*"]);
        let o = overlay(rules(&[], &["refs/heads/main", "refs/tags/*"]));
        let e = effective_protection(&b, Some(&o));
        assert!(e.ref_allowed("refs/heads/main"));
        assert!(!e.ref_allowed("refs/heads/dev"));
        assert!(!e.ref_allowed("refs/tags/v1"));
    }

    #[test]
    fn an_empty_layer_allows_any_ref_and_no_symbolic_ref_needs_every_layer_empty() {
        let e = effective_protection(&rules(&[], &[]), None);
        assert!(e.unrestricted_refs());
        assert!(e.admits_protection_ref(None));
        assert!(e.admits_protection_ref(Some("refs/pull/7/head")));

        let o = overlay(rules(&[], &["refs/heads/main"]));
        let e = effective_protection(&rules(&[], &[]), Some(&o));
        assert!(e.ref_allowed("refs/heads/main"));
        assert!(!e.ref_allowed("refs/heads/dev"));
        // A cron run has no symbolic ref: refused once any layer restricts.
        assert!(!e.admits_protection_ref(None));
    }

    #[test]
    fn wait_and_reason_take_the_stricter_side() {
        let mut b = rules(&[], &[]);
        b.wait_timer_s = 60;
        let o = overlay(EnvironmentProtectionRules {
            wait_timer_s: 10,
            require_reason: true,
            ..Default::default()
        });
        let e = effective_protection(&b, Some(&o));
        assert_eq!(e.wait_timer_s, 60);
        assert!(e.require_reason);
    }

    #[test]
    fn effective_admits_reason_matches_the_adr_0057_rule() {
        let o = overlay(EnvironmentProtectionRules {
            require_reason: true,
            ..Default::default()
        });
        let e = effective_protection(&rules(&[], &[]), Some(&o));
        let err = e.admits_reason(true, false).unwrap_err();
        assert!(err[0].contains("reason is required"));
        assert!(e.admits_reason(true, true).is_ok());
        assert!(e.admits_reason(false, false).is_ok());
    }

    // --- EnvironmentProjectPrivilegeGrant ---------------------------------

    const IMG: &str = "ghcr.io/acme/deployer@sha256:aaaa";

    fn grant(
        images: Vec<ImageGrant>,
        permit_k8s_overlay: bool,
    ) -> EnvironmentProjectPrivilegeGrant {
        EnvironmentProjectPrivilegeGrant {
            org: "acme".into(),
            environment: "prod".into(),
            project: "payments".into(),
            privileged_images: images,
            permit_k8s_overlay,
        }
    }

    /// One record per Project holding an overlay, a grant or both, in name
    /// order, each Project's eligibility decided by the Environment's own
    /// matcher — a Project made ineligible still shows what it holds.
    #[test]
    fn project_records_merge_overlays_and_grants_per_project() {
        let env = OrgEnvironment {
            id: EnvironmentId::from_random_bytes([0; 24]),
            org: "acme".into(),
            name: "prod".into(),
            display_name: None,
            description: String::new(),
            protection: EnvironmentProtectionRules::default(),
            eligibility: EnvironmentProjectEligibility::Projects(strings(&["pay*"])),
            created_at: 0,
            updated_at: 0,
            updated_by: "amy".into(),
        };
        let mut web = overlay(rules(&["alice"], &[]));
        web.project = "web".into();
        let records = EnvironmentProjectRecord::collect(
            &env,
            [overlay(rules(&["bob"], &[])), web],
            [grant(vec![], true)],
        );
        let summary: Vec<_> = records
            .iter()
            .map(|r| {
                (
                    r.project.as_str(),
                    r.eligible,
                    r.overlay.is_some(),
                    r.privilege_grant.is_some(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![("payments", true, true, true), ("web", false, true, false)]
        );
    }

    #[test]
    fn no_grant_admits_run_as_root_and_refuses_every_governed_grant() {
        let root = GrantRequest {
            run_as_root: true,
            ..Default::default()
        };
        let admitted =
            EnvironmentProjectPrivilegeGrant::admit_grants(None, &root, IMG, false).unwrap();
        assert!(admitted.run_as_root);

        let privileged = GrantRequest {
            privileged: true,
            ..Default::default()
        };
        let err = EnvironmentProjectPrivilegeGrant::admit_grants(None, &privileged, IMG, false)
            .unwrap_err();
        assert!(err[0].contains("not whitelisted"));
        assert!(!EnvironmentProjectPrivilegeGrant::permits_k8s_overlay(None));
    }

    #[test]
    fn a_grant_admits_exactly_its_whitelist() {
        let g = grant(
            vec![ImageGrant {
                image_digest: "sha256:aaaa".into(),
                privileged: true,
                capabilities: strings(&["NET_ADMIN"]),
            }],
            true,
        );
        let req = GrantRequest {
            privileged: true,
            add_capabilities: strings(&["NET_ADMIN"]),
            ..Default::default()
        };
        let admitted =
            EnvironmentProjectPrivilegeGrant::admit_grants(Some(&g), &req, IMG, false).unwrap();
        assert!(admitted.privileged);
        assert_eq!(admitted.add_capabilities, strings(&["NET_ADMIN"]));
        // Fork-PR lockout still wins over a grant.
        assert!(EnvironmentProjectPrivilegeGrant::admit_grants(Some(&g), &req, IMG, true).is_err());
        assert!(EnvironmentProjectPrivilegeGrant::permits_k8s_overlay(Some(
            &g
        )));
    }

    // --- properties --------------------------------------------------------

    /// Ref globs and symbolic refs from a small universe that collides often:
    /// exact, prefix-globbed, tag, PR, catch-all and a bare `main` (which
    /// matches no symbolic ref).
    const PATTERNS: &[&str] = &[
        "refs/heads/main",
        "refs/heads/*",
        "refs/heads/release/*",
        "refs/tags/*",
        "refs/tags/v*",
        "refs/pull/*",
        "*",
        "main",
    ];
    const REFS: &[&str] = &[
        "refs/heads/main",
        "refs/heads/dev",
        "refs/heads/release/1.2",
        "refs/tags/v1",
        "refs/tags/nightly",
        "refs/pull/7/head",
        "main",
    ];
    const PEOPLE: &[&str] = &["alice", "bob", "carol"];

    fn pick(universe: &'static [&'static str], max: usize) -> impl Strategy<Value = Vec<String>> {
        prop::collection::vec(prop::sample::select(universe), 0..=max)
            .prop_map(|xs| xs.into_iter().map(str::to_string).collect())
    }

    fn protection_rules() -> impl Strategy<Value = EnvironmentProtectionRules> {
        (pick(PEOPLE, 4), pick(PATTERNS, 3), 0u32..120, any::<bool>()).prop_map(
            |(approvers, allowed_refs, wait_timer_s, require_reason)| EnvironmentProtectionRules {
                approvers,
                allowed_refs,
                wait_timer_s,
                require_reason,
                approval_gate: ApprovalGateRules::default(),
            },
        )
    }

    fn project_overlay() -> impl Strategy<Value = EnvironmentProjectOverlay> {
        protection_rules().prop_map(overlay)
    }

    proptest! {
        /// ADR-0071 §3 **tighten-only**: whatever the baseline merged with an
        /// overlay admits, the baseline alone admits too — on every check
        /// admission makes — and every field is at least as strict.
        #[test]
        fn an_overlay_only_ever_tightens_the_baseline(
            baseline in protection_rules(),
            o in project_overlay(),
            approvals in pick(PEOPLE, 3),
        ) {
            let with = effective_protection(&baseline, Some(&o));
            let without = effective_protection(&baseline, None);

            for &r in REFS {
                prop_assert!(!with.ref_allowed(r) || without.ref_allowed(r), "{r}");
                prop_assert!(
                    !with.admits(r, &approvals).is_ok() || without.admits(r, &approvals).is_ok(),
                    "{r}"
                );
                // Exactly "matches both": the merge is the baseline's
                // decision AND the overlay's own.
                let overlay_alone = AllowedRefConstraint::from_layers([o.rules.allowed_refs.clone()]);
                prop_assert_eq!(
                    with.ref_allowed(r),
                    without.ref_allowed(r) && overlay_alone.allows(r),
                    "{}", r
                );
            }
            prop_assert!(
                !with.admits_protection_ref(None) || without.admits_protection_ref(None)
            );
            for human in [false, true] {
                for reason in [false, true] {
                    prop_assert!(
                        !with.admits_reason(human, reason).is_ok()
                            || without.admits_reason(human, reason).is_ok()
                    );
                }
            }

            for a in &baseline.approvers {
                prop_assert!(with.approvers.contains(a));
            }
            for a in &o.rules.approvers {
                prop_assert!(with.approvers.contains(a));
            }
            let mut seen = std::collections::BTreeSet::new();
            prop_assert!(with.approvers.iter().all(|a| seen.insert(a)), "duplicate approver");
            prop_assert!(with.wait_timer_s >= without.wait_timer_s);
            prop_assert!(!without.require_reason || with.require_reason);
        }

        /// The fail-open regression ADR-0071 §3 names: baseline
        /// `[refs/heads/main]` with overlay `[refs/tags/*]` admits **no**
        /// ref — not the "any ref" a list intersection (`[]`) would read as —
        /// and no event without a symbolic ref either, whatever else the two
        /// layers say.
        #[test]
        fn main_baseline_with_tags_overlay_admits_nothing(
            r in prop_oneof![prop::sample::select(REFS).prop_map(str::to_string), "\\PC*"],
            mut baseline in protection_rules(),
            mut o in project_overlay(),
            approvals in pick(PEOPLE, 3),
        ) {
            baseline.allowed_refs = vec!["refs/heads/main".into()];
            o.rules.allowed_refs = vec!["refs/tags/*".into()];
            let e = effective_protection(&baseline, Some(&o));
            prop_assert!(!e.ref_allowed(&r));
            prop_assert!(!e.unrestricted_refs());
            prop_assert!(!e.admits_protection_ref(None));
            prop_assert!(!e.admits_protection_ref(Some(&r)));
            prop_assert!(e.admits(&r, &approvals).is_err());
        }
    }

    /// cd43bf3: with `required_approvals = Some(n)`, n of the baseline's
    /// approvers must approve, and every overlay approver as well.
    #[test]
    fn n_of_the_baseline_approvers_and_every_overlay_approver() {
        let mut baseline = rules(&["amy", "bob", "cid"], &[]);
        baseline.approval_gate.required_approvals = Some(2);
        let p = effective_protection(&baseline, Some(&overlay(rules(&["olga"], &[]))));
        let approvals = |who: &[&str]| p.approval_violations(&strings(who));

        assert_eq!(
            approvals(&["amy", "bob"]),
            vec!["missing required approval from `olga`".to_string()],
            "two of the baseline without the overlay approver hold"
        );
        assert!(approvals(&["amy", "bob", "olga"]).is_empty());
        assert!(approvals(&["bob", "cid", "olga"]).is_empty());
        assert_eq!(
            approvals(&["amy", "olga"]),
            vec!["needs 2 approval(s) from `amy`, `bob`, `cid`; has 1".to_string()]
        );
        // The overlay approver does not count toward the baseline's two.
        assert!(!approvals(&["amy", "olga", "zed"]).is_empty());

        // Counted as the rules count them: three in, olga's missing.
        let counted = |who: &[&str]| p.approvals_counted(&strings(who));
        assert_eq!(p.approvals_needed(), 3);
        assert_eq!(counted(&["amy", "bob", "cid"]), 2);
        assert_eq!(counted(&["amy", "bob", "cid", "olga"]), 3);
        assert_eq!(counted(&["amy", "olga", "zed"]), 2);
        // Whose approval the release still waits on.
        let awaits = |who: &[&str], next: &str| p.awaits_approval_of(&strings(who), next);
        assert!(awaits(&["amy", "bob"], "olga"));
        assert!(
            !awaits(&["amy", "bob"], "cid"),
            "two of the baseline are in"
        );
        assert!(awaits(&["amy"], "cid"));
        assert!(!awaits(&["amy"], "amy"));
        assert!(!awaits(&[], "zed"));
    }
}
