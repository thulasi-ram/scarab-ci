//! Whether a gate may release by request now: the governing Environment's
//! rules at release time, and the yank of a library version its Step was
//! inlined from. Also whose approval a `manual` gate's wait counts
//! ([`ApprovalRule`]), and the reason a gate failed by request must give.
//!
//! The public gate handlers and the Plugin gate routes all release and fail
//! gates by request, so this sits below both. The dashboard's waiting list
//! reads the same rules, so it lists a gate for the people whose approval
//! the approve route would count.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use scarab_engine::{Db, DbError, DeployContext, RunId, StepId};
use scarab_policy::library::LibraryStore;
use scarab_project::{
    ApprovalProgress, ApproverGroup, ApproverRules, EffectiveProtection, EnvironmentGovernanceStore,
};

use crate::base::approvers::{Approvers, TeamCopies};
use crate::base::error::ApiError;
use crate::govern::libraries;
use crate::govern::refusal::Refusal;

/// What does not happen when a gate's Step was inlined from a yanked
/// library version.
const YANKED_REFUSED: &str = "the gate cannot release";

/// The checks a release of `step` of `run` by request must pass, made now
/// (ADR-0071 §2-3, ADR-0076 §6). Every path that releases a gate by request
/// (`approve_gate`, `release_gate_external`, a Plugin's release) reads one,
/// so none can drift into "no rules, release". Each caller applies the two
/// results in its own order: a token or Plugin release refuses on the
/// Environment first, while an approval takes the step-up decision from the
/// Environment, refuses a yanked Step before recording, and answers a held
/// Environment only after recording the approval.
///
/// Timer gates release inside the engine with no request to hold; the engine
/// asks [`Executor::gate_refusal`](scarab_engine::ports::Executor::gate_refusal)
/// first, and `SecretInjectingExecutor` answers it with the same Environment
/// check, so the gate fails with the reason.
pub(crate) struct GateRelease {
    /// The governing Environment's effective rules for this release.
    /// Fail-closed: a gate is the last point before the deploy proceeds, so
    /// an Environment that no longer exists, or no longer admits this
    /// Project, holds it with a 409 whose message starts with the caller's
    /// `held`; a store failure is its error. `Ok(None)` = a plain gate (no
    /// deploy context) or a hand-built state with no governance store,
    /// which releases as it always did.
    pub(crate) environment: Result<Option<EffectiveProtection>, ApiError>,
    /// A 409 when the gate's Step was inlined from a library version yanked
    /// in the Run's org, naming the version and the reason after "the gate
    /// cannot release"; a store failure is its error.
    pub(crate) step: Result<(), ApiError>,
}

impl GateRelease {
    /// Both checks for `step` of `run`, the Environment's under `ctx` (the
    /// Run's deploy context), with `held` before an Environment refusal.
    pub(crate) async fn check(
        db: &dyn Db,
        governance: Option<&dyn EnvironmentGovernanceStore>,
        libraries: Option<&dyn LibraryStore>,
        ctx: Option<&DeployContext>,
        run: &RunId,
        step: &StepId,
        held: &str,
    ) -> GateRelease {
        let environment = environment_rules(governance, ctx, held).await;
        let step = match libraries::stored_step_yank_refusal(db, libraries, run, &step.0).await {
            Ok(None) => Ok(()),
            Ok(Some(refusal)) => Err(ApiError::Conflict(format!("{YANKED_REFUSED}: {refusal}"))),
            Err(e) => Err(ApiError::Db(DbError::Other(e))),
        };
        GateRelease { environment, step }
    }
}

/// An Environment as a Project deploys to it: `(org, Project, Environment)`.
type EnvironmentKey = (String, String, String);

/// [`GateRelease::check`] for the many gates one list reads, with each
/// Environment's rules read once per (org, Project, Environment), each
/// org's yanks once and each member group once: the same two checks, made no
/// more often than the list needs them.
pub(crate) struct GateReleaseChecks<'a> {
    db: &'a dyn Db,
    governance: Option<&'a dyn EnvironmentGovernanceStore>,
    libraries: Option<&'a dyn LibraryStore>,
    approvers: Approvers<'a>,
    /// The rules of each Environment asked about; `None` when they cannot
    /// be resolved (the gate is held).
    environments: HashMap<EnvironmentKey, Option<Option<Arc<ApproverRules>>>>,
    /// The people of each member group asked about, by org.
    groups: HashMap<String, BTreeMap<String, ApproverGroup>>,
    /// Whether each org asked about has a yank (or its store failed).
    yanks: HashMap<String, bool>,
}

impl<'a> GateReleaseChecks<'a> {
    pub(crate) fn new(
        db: &'a dyn Db,
        governance: Option<&'a dyn EnvironmentGovernanceStore>,
        libraries: Option<&'a dyn LibraryStore>,
        approvers: Approvers<'a>,
    ) -> Self {
        Self {
            db,
            governance,
            libraries,
            approvers,
            environments: HashMap::new(),
            groups: HashMap::new(),
            yanks: HashMap::new(),
        }
    }

    /// The Environment rules `step` of `run` (a Run of `org`, deploying
    /// under `ctx` when it is a deploy Run) releases under now: `Some(None)`
    /// for a plain gate; `None` when no request may release it now, the two
    /// checks of [`GateRelease::check`] being that its Step was inlined from
    /// a yanked library version, or that the Environment's rules cannot be
    /// resolved (the gate is held), or a store failed answering either.
    pub(crate) async fn releasable(
        &mut self,
        org: &str,
        ctx: Option<&DeployContext>,
        run: &RunId,
        step: &StepId,
    ) -> Option<Option<Arc<ApproverRules>>> {
        let environment = match ctx {
            None => None,
            Some(c) => self.rules_of(c).await?,
        };
        if self.yanked(org, run, step).await {
            return None;
        }
        Some(environment)
    }

    /// The rules of `c`'s Environment for its Project, read once:
    /// `Some(None)` with no governance store, `None` when they cannot be
    /// resolved.
    async fn rules_of(&mut self, c: &DeployContext) -> Option<Option<Arc<ApproverRules>>> {
        let k = (c.org.clone(), c.project.clone(), c.environment.clone());
        if !self.environments.contains_key(&k) {
            let rules = match environment_rules(self.governance, Some(c), YANKED_REFUSED).await {
                Ok(Some(p)) => self.with_people(&c.org, p).await.map(Some),
                Ok(None) => Some(None),
                Err(_) => None,
            };
            self.environments.insert(k.clone(), rules);
        }
        self.environments.get(&k).cloned().flatten()
    }

    /// `p`, the rules of an Environment of `org`, with whom each approver
    /// stands for; `None` when a group cannot be read, which leaves the gate
    /// out of the list.
    async fn with_people(
        &mut self,
        org: &str,
        p: EffectiveProtection,
    ) -> Option<Arc<ApproverRules>> {
        let p = crate::base::people::canonical_protection(self.approvers.identities, &p).await;
        let known = self.groups.entry(org.to_string()).or_default();
        let unknown: Vec<String> = p
            .approvers
            .iter()
            .filter(|a| scarab_identity::names_a_group(a) && !known.contains_key(*a))
            .cloned()
            .collect();
        let read = self
            .approvers
            .groups(org, &unknown, &[], TeamCopies::AnyAge);
        match read.await {
            Ok(read) => known.extend(read),
            Err(e) => {
                tracing::warn!(org, error = %e, "gates that wait on a group are left out of the list: its members could not be read");
                return None;
            }
        }
        Some(Arc::new(ApproverRules::new(p, known.clone())))
    }

    /// Was `step` of `run` inlined from a library version yanked in `org`
    /// (or did a store fail answering)? Asked of the Run only when the org
    /// has a yank.
    async fn yanked(&mut self, org: &str, run: &RunId, step: &StepId) -> bool {
        if !self.org_has_yanks(org).await {
            return false;
        }
        let refusal =
            libraries::stored_step_yank_refusal(self.db, self.libraries, run, &step.0).await;
        !matches!(refusal, Ok(None))
    }

    /// Does `org` have a yank? A store failure answers yes, so the full
    /// check runs and fails closed.
    async fn org_has_yanks(&mut self, org: &str) -> bool {
        let Some(store) = self.libraries else {
            return false;
        };
        if let Some(has) = self.yanks.get(org) {
            return *has;
        }
        let has = store.yanks(org).await.map_or(true, |y| !y.is_empty());
        self.yanks.insert(org.to_string(), has);
        has
    }
}

/// Whose approval counts on a `manual` gate's wait, from its kind
/// ([`is_environment_approval_gate`](crate::api::runs::gates::is_environment_approval_gate)) and the Environment's rules resolved
/// now ([`GateRelease::environment`]). The approve route decides the
/// step-up and the release from it, and asks an Environment's rules whose
/// approval counts
/// ([`counts_approval_of`](ApproverRules::counts_approval_of)); the
/// dashboard's waiting list decides whom a wait waits on
/// ([`ApprovalRule::waiting_on`]).
pub(crate) enum ApprovalRule<'a> {
    /// A plain gate, a Fork Run approval gate, or an Environment approval
    /// gate of an Environment with no approvers: the first approval of a
    /// person with write on the repository releases it.
    Plain,
    /// An Environment approval gate of an Environment with no approvers that
    /// refuses self-approval (ADR 0112): a person with write on the repository
    /// releases it, but nobody who asked for the Run.
    SomebodyElse(&'a ApproverRules),
    /// An Environment approval gate of an Environment with approvers: only
    /// theirs count, as many as its rules need, and each needs a step-up.
    Approvers(&'a ApproverRules),
    /// An Environment approval gate whose rules cannot be resolved (the
    /// Environment is gone, no longer admits the Project, or the store
    /// failed): an approval needs a step-up. The approve route records it
    /// and releases no gate of the Run, of any kind, until the rules
    /// resolve; a reject is the way out.
    Held,
}

/// How a wait waits on someone ([`ApprovalRule::waiting_on`]).
pub(crate) enum Awaits {
    /// Their approval is missing.
    Approval(ApprovalProgress),
    /// It has enough approvals of an Environment's approvers, theirs may be
    /// among them. With no wait timer running nothing releases it until one
    /// of them approves again
    /// ([`waiting_on_again`](ApproverRules::waiting_on_again)).
    Again(ApprovalProgress),
}

impl<'a> ApprovalRule<'a> {
    /// The rule of a gate whose Environment's rules resolved to `rules`
    /// (`None`: they could not be, and the gate is held).
    pub(crate) fn of(approval_gate: bool, rules: Option<Option<&'a ApproverRules>>) -> Self {
        match rules {
            _ if !approval_gate => ApprovalRule::Plain,
            Some(Some(p)) if p.has_approvers() => ApprovalRule::Approvers(p),
            Some(Some(p)) if p.refuses_self_approval() => ApprovalRule::SomebodyElse(p),
            Some(_) => ApprovalRule::Plain,
            None => ApprovalRule::Held,
        }
    }

    /// How a wait waits on `person`, with the approvals that count on it,
    /// `given` who approved it so far, for a person with write on the Run's
    /// repository; `None` when it does not wait on them.
    /// `given` must be ids
    /// ([`people::canonical_ids`](crate::base::people::canonical_ids)).
    ///
    /// The static part of what the approve route judges: while an approval
    /// is missing, someone who already approved is not waited on again, nor
    /// is someone whose approval an Environment's rules would not count, nor
    /// anyone while the gate is held. (A plain or Fork Run approval gate of a Run whose
    /// Environment cannot be resolved is held too, though its rule is
    /// [`Plain`](Self::Plain): its caller checks
    /// [`GateRelease::environment`].) What is decided only when an
    /// approval arrives — a `gate.resolve` Policy's `require_approval` or
    /// `require_step_up`, the step-up itself, a token's kind — is not
    /// judged here: a person who passes these checks counts as one the wait
    /// waits on.
    ///
    /// On an Environment approval gate with approvers only the approvals
    /// its rules count are counted
    /// ([`waiting_on`](ApproverRules::waiting_on)), so
    /// an approval from anyone else is recorded and counts for nothing.
    pub(crate) fn waiting_on(&self, given: &[String], person: &str) -> Option<Awaits> {
        match self {
            ApprovalRule::Held => None,
            ApprovalRule::Plain => {
                (!given.iter().any(|g| g == person)).then_some(Awaits::Approval(ApprovalProgress {
                    counted: given.len(),
                    needed: 1,
                }))
            }
            ApprovalRule::Approvers(p) | ApprovalRule::SomebodyElse(p) => p
                .waiting_on(given, person)
                .map(Awaits::Approval)
                .or_else(|| p.waiting_on_again(given, person).map(Awaits::Again)),
        }
    }
}

/// What the page of a Run under `ctx` (its deploy context) says of its
/// waiting Environment approval gates, from the Environment's rules resolved
/// once.
pub(crate) struct WaitingApproval {
    /// Whether they wait on the Environment's approvers (flow audit 0.14.0
    /// M10): its rules resolve with approvers, or cannot be resolved now (the
    /// gate is held). `false` when they resolve with none: the first approval
    /// of anyone with write releases it, as [`ApprovalRule::of`] decides. A
    /// group is an approver whoever is in it, so nothing asks who is.
    pub(crate) needs_approvers: bool,
    /// The rules, where whoever asked for the Run does not count
    /// (ADR 0112), not yet told who that is. `None` also when a group could
    /// not be read: the page then does not say it, and the approve route does.
    pub(crate) refuses_self_approval: Option<ApproverRules>,
}

impl WaitingApproval {
    pub(crate) async fn read(
        governance: Option<&dyn EnvironmentGovernanceStore>,
        approvers: Approvers<'_>,
        ctx: Option<&DeployContext>,
    ) -> Self {
        let Ok(rules) = environment_rules(governance, ctx, "held").await else {
            return Self {
                needs_approvers: true,
                refuses_self_approval: None,
            };
        };
        let needs_approvers = rules.as_ref().is_some_and(|p| !p.approvers.is_empty());
        let refuses_self_approval = match (rules, ctx) {
            (Some(p), Some(c)) if p.refuses_self_approval() => approvers
                .rules(&c.org, &p, &[])
                .await
                .inspect_err(|e| tracing::warn!(org = %c.org, error = %e, "a Run page does not say whose approval is left out: a group could not be read"))
                .ok(),
            _ => None,
        };
        Self {
            needs_approvers,
            refuses_self_approval,
        }
    }
}

/// [`GateRelease::environment`]: the Run's Environment's effective rules
/// for its Project, resolved now.
async fn environment_rules(
    governance: Option<&dyn EnvironmentGovernanceStore>,
    ctx: Option<&DeployContext>,
    held: &str,
) -> Result<Option<EffectiveProtection>, ApiError> {
    let (Some(c), Some(store)) = (ctx, governance) else {
        return Ok(None);
    };
    let governance = store
        .deploy_governance(&c.org, &c.project, &c.environment)
        .await?;
    match governance {
        None => Err(ApiError::Conflict(format!(
            "{held}: {}",
            Refusal::UnknownEnvironment {
                org: &c.org,
                project: &c.project,
                environment: &c.environment,
            }
        ))),
        Some(g) if !g.eligible => Err(ApiError::Conflict(format!(
            "{held}: {}",
            Refusal::NotEligible {
                org: &c.org,
                project: &c.project,
                environment: &c.environment,
            }
        ))),
        Some(g) => Ok(Some(g.effective_protection())),
    }
}

/// The longest gate-reject reason accepted, in bytes (after trimming).
const GATE_REJECT_REASON_MAX_BYTES: usize = 1024;

/// A reject reason, trimmed and bounded (1..=1024 bytes), or a 400. A NUL
/// is refused too: Postgres cannot store it, so it would fail the write.
pub(crate) fn gate_reject_reason(reason: &str) -> Result<&str, ApiError> {
    let reason = reason.trim();
    if reason.is_empty() || reason.len() > GATE_REJECT_REASON_MAX_BYTES {
        return Err(ApiError::BadRequest(format!(
            "reason is required: 1 to {GATE_REJECT_REASON_MAX_BYTES} bytes"
        )));
    }
    if reason.contains('\0') {
        return Err(ApiError::BadRequest(
            "reason contains a NUL character".into(),
        ));
    }
    Ok(reason)
}
