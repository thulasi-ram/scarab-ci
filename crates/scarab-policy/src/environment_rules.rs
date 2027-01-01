//! The Environment's approval-gate rules as built-in rules of the engine
//! (ADR-0078 §6, ADR-0075 §12): the first typed settings the engine
//! evaluates. The settings stay typed and are edited where they were
//! (`EffectiveProtection`, the Environment's baseline and each Project
//! overlay); each checkpoint evaluates them here, and the
//! [`PolicyResult`] each returns goes into that checkpoint's
//! [`PolicyDecision`](crate::decision::PolicyDecision) next to the CEL
//! Policies' results ([`evaluate_with_builtins`](crate::evaluate::evaluate_with_builtins)).
//!
//! - `run.create` ([`gate_requirement`]): a Step that uses the Environment's
//!   authority with no `manual` gate upstream gets the Environment's gate,
//!   or, in missing-gate mode `refuse`, the Run is refused. A Run whose
//!   Environment approval gate has a `gate.approve_when` is refused
//!   (ADR-0091 §2).
//! - `gate.resolve` ([`gate_release`]): an Environment approval gate
//!   releases when its approvals meet the Environment's approvers and
//!   required count, the Run's ref is allowed, and the wait timer has run
//!   out on the gate's wait clock.
//! - `step.admit` ([`launch_recheck`]): at every launch of a Step that uses
//!   the Environment's authority, the ref is still allowed and one
//!   Environment approval gate upstream has released, with the approver set
//!   its release recorded unchanged, within the maximum approval age, and,
//!   where the approvers name a member group, approved by people who still
//!   meet the rules. Where the Environment refuses self-approval (ADR 0112),
//!   nobody who asked for the Run or for this launch is among them.
//!   Any Step, authority or not, that no such gate admits gets no
//!   credentials for its cloud identities: they are themselves authority
//!   over the Environment's cloud roles. A cloud identity an org admin marked
//!   usable before approval (ADR 0107) is the exception: a Step that uses
//!   nothing else needs the allowed ref only.
//!
//! A built-in rule's result names it by a `builtin:` id, as the plugin
//! default's does ([`PLUGINS_DEFAULT_ID`](crate::evaluate::PLUGINS_DEFAULT_ID)).
//! Being fixed in code, it is not part of the PolicySetDigest.

use scarab_pipeline::{GuardedOff, PipelineIr};
use scarab_project::{
    ApproverRules, AskedBy, DeployNeeds, EffectiveProtection, MissingGateMode, NoLongerMet,
};

use crate::approval_gate as ag;
use crate::decision::{PolicyOutcome, PolicyResult};
use crate::ir::Level;
use crate::policy::Mode;
use crate::run_create::EnvironmentUse;

/// The `policy_id` of the `run.create` rule: the gate requirement.
pub const GATE_REQUIREMENT_ID: &str = "builtin:environment_approval_gate";
/// The `policy_id` of the `gate.resolve` rule: the release rules.
pub const GATE_RELEASE_ID: &str = "builtin:environment_approval_release";
/// The `policy_id` of the `step.admit` rule: the launch-time re-check.
pub const LAUNCH_RECHECK_ID: &str = "builtin:environment_approval_recheck";

/// A built-in rule's result: enforced, at the org level (an Environment's
/// baseline is the org's; a Project overlay only tightens it).
fn builtin(id: &str, name: &str, outcome: PolicyOutcome) -> PolicyResult {
    PolicyResult {
        policy_id: id.to_string(),
        version: 0,
        name: name.to_string(),
        level: Level::Org,
        mode: Mode::Enforce,
        outcome,
        before_approval: None,
    }
}

/// What the gate requirement decided for a Run.
#[derive(Clone, Debug, PartialEq)]
pub struct GateRequirement {
    /// The Run as it is stored: with the Environment's gate when one was
    /// added, every `manual` gate marked an Environment approval gate or not.
    pub ir: PipelineIr,
    /// The rule's result; `None` when it does not apply (the Environment has
    /// no approvers).
    pub result: Option<PolicyResult>,
    /// Why the Run is refused: in missing-gate mode `refuse`, naming the
    /// YAML to add; or an Environment approval gate with a condition, naming
    /// the gate. `result` then holds the refusal too.
    pub refusal: Option<String>,
}

/// The gate requirement at `run.create` (ADR-0078 §1-3), for a Run governed
/// by `environment` with `protection` as its effective rules. Where the
/// Environment has approvers and a Step uses its authority with no `manual`
/// gate upstream, the Environment adds one gate in front of the earliest
/// such Steps, or, in missing-gate mode `refuse`, the Run is refused. Then
/// every `manual` gate is marked with whether it is an Environment approval
/// gate, and the Run is refused when one of those has a `gate.approve_when`
/// (ADR-0091 §2): its Results are written by the commit's own code, so
/// anyone who can push could approve it and receive the Environment's
/// authority without its approvers. Steps in `guarded_off` (their `when:`
/// is false) are left out.
pub fn gate_requirement(
    ir: &PipelineIr,
    environment: &str,
    protection: Option<&EffectiveProtection>,
    guarded_off: &GuardedOff,
) -> GateRequirement {
    let mut ir = ir.clone();
    let mut result = None;
    if let Some(p) = protection.filter(|p| !p.approvers.is_empty()) {
        let settings = &p.approval_gate;
        let mut with_gate = ir.clone();
        let outcome = match ag::add_environment_approval_gate(
            &mut with_gate,
            environment,
            settings.added_gate_expiry_s,
            guarded_off,
        ) {
            None => PolicyOutcome::Passed,
            Some(added) if settings.missing_gate == MissingGateMode::Refuse => {
                let gate = with_gate.steps.iter().find(|s| s.id == added.id);
                let needs = gate.map(|g| g.needs.0.join(", ")).unwrap_or_default();
                let quote = |ids: &[String]| {
                    ids.iter()
                        .map(|i| format!("`{i}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let missing = ag::steps_missing_approval_gate(&ir, guarded_off);
                let refusal = format!(
                    "environment `{environment}` has approvers, and these Steps use its \
                     authority with no `gate: manual` upstream: {}. It refuses such a Run \
                     rather than add a gate: add `- {{ id: approve, gate: manual, needs: \
                     [{needs}] }}` and put `approve` in the `needs` of {}",
                    quote(&missing),
                    quote(&added.fronts),
                );
                ag::mark_environment_approval_gates(&mut ir);
                return GateRequirement {
                    ir,
                    result: Some(builtin(
                        GATE_REQUIREMENT_ID,
                        "environment-approval-gate",
                        PolicyOutcome::Denied {
                            messages: vec![refusal.clone()],
                        },
                    )),
                    refusal: Some(refusal),
                };
            }
            Some(added) => {
                ir = with_gate;
                PolicyOutcome::GateAdded {
                    gate: added.id,
                    fronts: added.fronts,
                }
            }
        };
        result = Some(builtin(
            GATE_REQUIREMENT_ID,
            "environment-approval-gate",
            outcome,
        ));
    }
    ag::mark_environment_approval_gates(&mut ir);
    let conditioned: Vec<String> = conditioned_approval_gates(&ir, environment)
        .into_iter()
        .map(|(_, why)| why)
        .collect();
    if !conditioned.is_empty() {
        return GateRequirement {
            refusal: Some(conditioned.join("; ")),
            result: Some(builtin(
                GATE_REQUIREMENT_ID,
                "environment-approval-gate",
                PolicyOutcome::Denied {
                    messages: conditioned,
                },
            )),
            ir,
        };
    }
    GateRequirement {
        ir,
        result,
        refusal: None,
    }
}

/// Why every Run of `ir` in `environment` is refused for a `gate.approve_when`
/// on an Environment approval gate: each such gate's id and the message; empty
/// when none.
/// It does not depend on the Environment's rules, so `scarab validate` reports
/// it without asking the server.
pub fn conditioned_approval_gate_refusals(
    ir: &PipelineIr,
    environment: &str,
) -> Vec<(String, String)> {
    let mut ir = ir.clone();
    ag::mark_environment_approval_gates(&mut ir);
    conditioned_approval_gates(&ir, environment)
}

/// Why `ir`, its gates marked, is refused: the id and a message for each Environment
/// approval gate with a `gate.approve_when`, naming the Step after it that
/// uses the Environment's authority. A gate an installed library or a
/// library file brings cannot be edited in the Pipeline, so its message says
/// to put a gate of the Pipeline's own before that Step instead.
fn conditioned_approval_gates(ir: &PipelineIr, environment: &str) -> Vec<(String, String)> {
    ir.steps
        .iter()
        .filter(|s| {
            s.counts_as_environment_approval_gate()
                && s.gate.as_ref().is_some_and(|g| g.approve_when.is_some())
        })
        .map(|gate| {
            let steps = ag::authority_steps_after(ir, &gate.id);
            let step = steps.first().copied().unwrap_or("");
            let library = gate.origin.iter().find(|o| {
                matches!(
                    o.kind,
                    scarab_pipeline::OriginKind::Library | scarab_pipeline::OriginKind::File
                )
            });
            let (from, fix) = match library {
                Some(lib) => (
                    format!(" (from library `{}`)", lib.name),
                    format!(
                        "put a `gate: manual` of the Pipeline's own before Step `{step}`, or \
                         leave the Environment out of the Run"
                    ),
                ),
                None => (String::new(), "remove `approve_when` from it".to_string()),
            };
            let why = format!(
                "gate `{}`{from} has `gate.approve_when`, but Step `{step}` after it uses \
                 environment `{environment}`'s authority (a Step counts even when its `when:` \
                 leaves it out of the Run), so it is the Environment's approval gate and only \
                 its approvers decide it; {fix}",
                gate.id
            );
            (gate.id.clone(), why)
        })
        .collect()
}

/// What the release rules of an Environment approval gate read.
#[derive(Clone, Copy, Debug)]
pub struct GateReleaseFacts<'a> {
    /// The Run's symbolic ref.
    pub git_ref: &'a str,
    /// The Environment's effective rules for the Run's Project, now.
    pub protection: &'a ApproverRules,
    /// The Principals who have approved in the gate's current wait.
    pub approvals: &'a [String],
    /// When the gate's current wait began (unix ms).
    pub wait_began_ms: i64,
    pub now_ms: i64,
}

/// The approvals of an Environment approval gate met the rules: the approver
/// set they met, which every launch behind the gate compares against, and
/// when the wait timer runs out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalMet {
    pub approvers: Vec<String>,
    pub required: Option<u32>,
    pub release_at: i64,
}

/// What the release rules decided for one approval.
#[derive(Clone, Debug, PartialEq)]
pub struct GateRelease {
    /// [`PolicyOutcome::Passed`] when the gate may release now,
    /// [`PolicyOutcome::Requires`] with what it still lacks otherwise.
    pub result: PolicyResult,
    /// `Some` once the approvals meet the rules, even while the wait timer
    /// holds the gate.
    pub met: Option<ApprovalMet>,
}

/// The release rules of an Environment approval gate at `gate.resolve`
/// (ADR-0078 §1, §4): the ref is allowed and the approvals meet the
/// Environment's approvers and required count (`ApproverRules::release`),
/// and the wait timer, counted from the start of the gate's current wait,
/// has run out. Approvals given before the timer runs out count.
pub fn gate_release(f: GateReleaseFacts<'_>) -> GateRelease {
    let release = |outcome| builtin(GATE_RELEASE_ID, "environment-approval-release", outcome);
    let scarab_project::Release {
        release_at,
        timer_s,
        approver_set: (approvers, required),
    } = match f
        .protection
        .release(f.git_ref, f.approvals, f.wait_began_ms)
    {
        Ok(released) => released,
        Err(violations) => {
            return GateRelease {
                result: release(PolicyOutcome::Requires {
                    messages: violations,
                }),
                met: None,
            }
        }
    };
    let outcome = if f.now_ms < release_at {
        PolicyOutcome::Requires {
            messages: vec![format!(
                "the approvals are in; the wait timer of {timer_s} s runs for {} s more",
                (release_at - f.now_ms + 999) / 1000
            )],
        }
    } else {
        PolicyOutcome::Passed
    };
    GateRelease {
        result: release(outcome),
        met: Some(ApprovalMet {
            approvers,
            required,
            release_at,
        }),
    }
}

/// One Environment approval gate upstream of a Step being launched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamGateFacts {
    pub gate: String,
    /// When the gate released (unix ms); `None` while it has not.
    pub released_at: Option<i64>,
    /// The approver set its approvals met and the required count, when the
    /// release recorded them (a gate released before that record existed
    /// has none).
    pub met: Option<(Vec<String>, Option<u32>)>,
    /// Whose approvals of the gate's last wait still count (ids), to ask
    /// whether they still meet rules that name a member group or refuse
    /// self-approval. `None` leaves that unasked: a Step that is already
    /// running keeps its credentials when its approver leaves a group
    /// (ADR-0098 §5) or asks for the Run.
    pub approvals: Option<Vec<String>>,
    /// Who asked for the gate's wait and for this launch (ADR 0112 §2). Read
    /// only where the Environment refuses self-approval.
    pub asked: AskedBy,
    /// Why each other approval does not count, naming its approver.
    pub uncounted: Vec<String>,
}

/// What the launch-time re-check reads.
#[derive(Clone, Copy, Debug)]
pub struct LaunchFacts<'a> {
    pub environment: &'a str,
    /// The Run's symbolic ref.
    pub git_ref: &'a str,
    /// The Environment's effective rules for the Run's Project, now.
    pub protection: &'a ApproverRules,
    pub step: &'a str,
    /// What the Step uses of the Environment
    /// ([`environment_use`](crate::run_create::environment_use)); `None` when
    /// the Run has no stored pipeline or the Step is not in it, which is
    /// refused as a Step whose use needs an approval.
    pub uses: Option<EnvironmentUse>,
    /// The Environment approval gates upstream of the Step, in Pipeline
    /// order.
    pub approval_gates: &'a [UpstreamGateFacts],
    pub now_ms: i64,
}

/// What the launch-time re-check decided.
#[derive(Clone, Debug, PartialEq)]
pub struct LaunchCheck {
    /// The rule's result; `None` when the Environment has no approvers and
    /// the Run's ref is still allowed.
    pub result: Option<PolicyResult>,
    /// Why the Step may not use the Environment's authority now.
    pub refusal: Option<String>,
    /// No Environment approval gate upstream admits the Step now, in an
    /// Environment with approvers: none has released, or none that did
    /// passes the checks an authority Step's launch makes (the ref, the
    /// approver set, the maximum approval age). In an Environment with no
    /// approvers, the Run's ref is no longer allowed. The Step gets no cloud
    /// identity credentials (ADR-0075 §3, ADR-0090), but for an identity
    /// usable before approval (ADR 0107). It is refused when its use of the
    /// Environment's authority needs an approval, and when it uses the
    /// authority at all on a ref no longer allowed.
    pub before_approval: bool,
}

/// The launch-time re-check at `step.admit` (ADR-0075 §3, ADR-0078 §5), at
/// every launch, reruns and retries included. In any Environment, a Step
/// that uses its authority is refused when the Run's ref is no longer
/// allowed, and every other Step is treated as before approval. In an
/// Environment with approvers, a Step that uses its authority is refused unless the Run's
/// ref is still allowed and an Environment approval gate upstream of it has
/// released, recorded the approver set the Environment has now, is no older
/// than the maximum approval age, and was approved by people who still meet
/// rules that name a member group or refuse self-approval. In an Environment
/// with no approvers that refuses self-approval, a Step with no such gate
/// launches, and one behind a released gate needs the approval of somebody who
/// did not ask for it. One such gate is enough; when none
/// qualifies, the refusal is the one for the gate latest in the Pipeline.
/// External, timer and plugin gates are never approval gates, so a Step
/// behind only those is refused whatever released them.
///
/// A Step that uses only cloud identities usable before approval (ADR 0107)
/// needs no gate, and is refused when the Run's ref is no longer allowed.
///
/// The same test decides whether every Step gets its other cloud identities,
/// whether or not the Step uses the authority otherwise: a cloud role
/// trusts the Environment's id, so a Step that no qualifying gate admits
/// gets no credential naming it ([`LaunchCheck::before_approval`]).
pub fn launch_recheck(f: LaunchFacts<'_>) -> LaunchCheck {
    // With no approvers only the ref is checked again (flow audit B5): an
    // admin who restricts the refs stops a rerun from a ref no longer
    // allowed, as with approvers. A ref still allowed records nothing.
    let Some(needs) = f.protection.deploy_needs(f.git_ref) else {
        return LaunchCheck {
            result: None,
            refusal: None,
            before_approval: false,
        };
    };
    let ref_allowed = match needs {
        DeployNeeds::Approval { ref_allowed, .. } => ref_allowed,
        DeployNeeds::AllowedRef => false,
        DeployNeeds::NotTheirOwn => true,
    };
    let judges_gates = needs != DeployNeeds::NotTheirOwn || !f.approval_gates.is_empty();
    if !judges_gates {
        return LaunchCheck {
            result: None,
            refusal: None,
            before_approval: false,
        };
    }
    let unqualified = refusal(f, needs);
    let before_approval = unqualified.is_some();
    // A Step the stored pipeline does not describe is refused, as the
    // approve route refuses (flow audit 0.14.0 L18).
    let refusal = match f.uses {
        Some(EnvironmentUse::Nothing) => None,
        // `unqualified` may name the missing gate, which this Step does not
        // need: the ref is asked about by itself.
        Some(EnvironmentUse::BeforeApproval) => (!ref_allowed).then(|| ref_no_longer_allowed(f)),
        Some(EnvironmentUse::NeedsApproval) | None => unqualified,
    };
    let outcome = match &refusal {
        None => PolicyOutcome::Passed,
        Some(r) => PolicyOutcome::Denied {
            messages: vec![r.clone()],
        },
    };
    let mut result = builtin(LAUNCH_RECHECK_ID, "environment-approval-recheck", outcome);
    result.before_approval = Some(before_approval);
    LaunchCheck {
        result: Some(result),
        refusal,
        before_approval,
    }
}

/// What the release-time re-check of an Environment approval gate reads.
#[derive(Clone, Copy, Debug)]
pub struct ReleaseFacts<'a> {
    pub environment: &'a str,
    /// The Run's symbolic ref.
    pub git_ref: &'a str,
    /// The Environment's effective rules for the Run's Project, now.
    pub protection: &'a ApproverRules,
    pub gate: &'a str,
    /// The approver set and required count the gate's approvals met, as
    /// its current wait recorded them.
    pub met: &'a (Vec<String>, Option<u32>),
    /// When the gate's current wait began: the wait timer counts from it.
    /// `None` when the gate has no open wait, which no timer holds.
    pub wait_began_ms: Option<i64>,
    /// The approvals of the gate's current wait that still count (ids).
    pub counted: &'a [String],
    /// Why each other approval does not count, naming its approver.
    pub uncounted: &'a [String],
    pub now_ms: i64,
}

/// The launch-time re-check, made when an Environment approval gate whose
/// approvals met the rules releases on its own (the wait timer ran out)
/// (flow audit 0.14.0 L9): the Run's ref is still allowed and the
/// Environment's approver set is still the one the approvals met. A change
/// to the Environment's rules while the gate waits is refused at the
/// release, with the reason a launch behind the gate would give, instead
/// of at that launch. The approval's age counts from the release, so the
/// maximum approval age never refuses here. An Environment that has no
/// approvers now checks the ref only, as a launch does.
///
/// The wait timer is the Environment's as it is now: the release was
/// scheduled for when the timer the approvals met ran out, and a timer
/// lengthened since has not run out yet. That release is refused too; a
/// shortened timer only means the gate released later than it had to.
///
/// An approval whose approver no longer holds Write on the Project, or
/// left the org after approving, does not count: when the approvals that
/// still count no longer meet the rules, the release is refused with why
/// each other one does not. So it is when an approver is no longer in the
/// member group their approval counted for.
pub fn release_recheck(f: ReleaseFacts<'_>) -> Option<String> {
    let gates = [UpstreamGateFacts {
        gate: f.gate.to_string(),
        released_at: Some(f.now_ms),
        met: Some(f.met.clone()),
        // Asked last, below: an approval that does not count has its own
        // reason.
        approvals: None,
        asked: AskedBy::default(),
        uncounted: Vec::new(),
    }];
    let launch = LaunchFacts {
        environment: f.environment,
        git_ref: f.git_ref,
        protection: f.protection,
        step: f.gate,
        uses: Some(EnvironmentUse::NeedsApproval),
        approval_gates: &gates,
        now_ms: f.now_ms,
    };
    f.protection
        .deploy_needs(f.git_ref)
        .and_then(|needs| refusal(launch, needs))
        .or_else(|| timer_not_run_out(f))
        .or_else(|| approvals_no_longer_count(f))
        .or_else(|| members_changed(f.protection, f.environment, f.gate, f.counted, &[]))
}

/// The refusal when the people who approved `gate` no longer meet rules that
/// name a member group or refuse self-approval: someone left the group, who is
/// in it has not been read for too long, an approval stopped counting, for the
/// reasons in `uncounted`, or somebody who approved also asked for the Run.
fn members_changed(
    rules: &ApproverRules,
    environment: &str,
    gate: &str,
    approvals: &[String],
    uncounted: &[String],
) -> Option<String> {
    rules.still_met(approvals).err().map(|why| match why {
        NoLongerMet::Members(_) if !uncounted.is_empty() => {
            no_longer_count(environment, gate, uncounted)
        }
        NoLongerMet::Members(lacks) => format!(
            "the members of environment `{environment}`'s approver groups changed, and the \
             approvals of Environment approval gate `{gate}` no longer meet its rules: {}; rerun \
             the gate to ask the approvers again",
            lacks.join("; ")
        ),
        NoLongerMet::Unread(why) => format!(
            "the approvals of Environment approval gate `{gate}` cannot be checked again: {}; \
             rerun the gate for a fresh approval",
            why.join("; ")
        ),
        NoLongerMet::Asked(lacks) => format!(
            "environment `{environment}` does not count the approval of whoever asked for a \
             Run, and without it Environment approval gate `{gate}` lacks: {}; rerun the gate, \
             so that somebody else approves",
            lacks.join("; ")
        ),
    })
}

/// The refusal of a release whose approvals that still count no longer
/// meet the rules.
fn approvals_no_longer_count(f: ReleaseFacts<'_>) -> Option<String> {
    if f.uncounted.is_empty() {
        return None;
    }
    f.protection
        .release(f.git_ref, f.counted, f.wait_began_ms.unwrap_or(f.now_ms))
        .is_err()
        .then(|| no_longer_count(f.environment, f.gate, f.uncounted))
}

fn no_longer_count(environment: &str, gate: &str, uncounted: &[String]) -> String {
    format!(
        "the approvals of Environment approval gate `{gate}` no longer meet environment \
         `{environment}`'s rules: {}; rerun the gate to ask the approvers again",
        uncounted.join("; ")
    )
}

/// The refusal of a release before the Environment's wait timer, counted
/// from the start of the gate's wait, has run out.
fn timer_not_run_out(f: ReleaseFacts<'_>) -> Option<String> {
    let timer_s = f.protection.wait_timer_s();
    let release_at = f
        .wait_began_ms?
        .saturating_add(i64::from(timer_s).saturating_mul(1000));
    (f.now_ms < release_at).then(|| {
        format!(
            "environment `{}`'s wait timer is now {timer_s} s, longer than when the approvals \
             of Environment approval gate `{}` met the rules, and runs for {} s more; rerun \
             the gate to ask the approvers again",
            f.environment,
            f.gate,
            (release_at - f.now_ms + 999) / 1000
        )
    })
}

fn ref_no_longer_allowed(f: LaunchFacts<'_>) -> String {
    format!(
        "ref `{}` is no longer allowed to deploy to environment `{}`",
        f.git_ref, f.environment
    )
}

/// Why no approval gate upstream gives the Step what the deploy `needs`.
fn refusal(f: LaunchFacts<'_>, needs: DeployNeeds) -> Option<String> {
    let (env, id) = (f.environment, f.step);
    let (ref_allowed, approver_set, max_age_s) = match needs {
        DeployNeeds::AllowedRef => return Some(ref_no_longer_allowed(f)),
        DeployNeeds::NotTheirOwn => return own_approval(f),
        DeployNeeds::Approval {
            ref_allowed,
            approver_set,
            max_age_s,
        } => (ref_allowed, approver_set, max_age_s),
    };
    if f.approval_gates.is_empty() {
        return Some(format!(
            "step `{id}` uses environment `{env}`'s authority, and no Environment approval gate \
             is upstream of it: the Run was created before `{env}` had approvers, or no `gate: \
             manual` guards the step; start a new Run so `{env}` can add its gate"
        ));
    }
    if !ref_allowed {
        return Some(ref_no_longer_allowed(f));
    }
    let max_age_ms = i64::from(max_age_s) * 1000;
    // One released approval gate upstream that passes every check admits
    // the Step: an older gate further up (a QA sign-off a day ago) does not
    // refuse a deploy a fresh approval released. When none passes, the
    // reason given is that of the gate latest in the Pipeline.
    let mut refusal = None;
    for gate in f.approval_gates.iter().rev() {
        let why = match gate.released_at {
            None => format!(
                "Environment approval gate `{}` upstream of step `{id}` has not released",
                gate.gate
            ),
            Some(released) => {
                let age_ms = f.now_ms.saturating_sub(released);
                if age_ms > max_age_ms {
                    format!(
                        "Environment approval gate `{}` released {} s ago, longer than \
                         environment `{env}`'s maximum approval age of {max_age_s} s; rerun the \
                         gate to ask the approvers again",
                        gate.gate,
                        age_ms / 1000,
                    )
                } else if gate.met.as_ref().is_some_and(|m| *m != approver_set) {
                    format!(
                        "environment `{env}`'s approvers changed since the approvals of \
                         Environment approval gate `{}` met them; rerun the gate to ask the \
                         approvers again",
                        gate.gate
                    )
                } else {
                    approvals_changed(f, gate)?
                }
            }
        };
        refusal.get_or_insert(why);
    }
    refusal
}

/// Why the approvals of `gate` do not meet the rules for this launch, where
/// they are asked about ([`UpstreamGateFacts::approvals`]).
fn approvals_changed(f: LaunchFacts<'_>, gate: &UpstreamGateFacts) -> Option<String> {
    let approvals = gate.approvals.as_ref()?;
    let rules = f.protection.clone().asked_by(gate.asked.clone());
    members_changed(
        &rules,
        f.environment,
        &gate.gate,
        approvals,
        &gate.uncounted,
    )
}

/// The refusal of a launch into an Environment with no approvers that refuses
/// self-approval: every gate in front of the Step was released by somebody who
/// asked for it. One gate somebody else approved is enough.
fn own_approval(f: LaunchFacts<'_>) -> Option<String> {
    let mut refusal = None;
    for gate in f.approval_gates.iter().rev() {
        if gate.released_at.is_some() {
            refusal.get_or_insert(approvals_changed(f, gate)?);
        }
    }
    refusal
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_project::{ApprovalGateRules, EnvironmentProtectionRules};

    fn protection(approvers: &[&str], refuse: bool) -> EffectiveProtection {
        let rules = EnvironmentProtectionRules {
            approvers: approvers.iter().map(|a| a.to_string()).collect(),
            approval_gate: ApprovalGateRules {
                missing_gate: if refuse {
                    MissingGateMode::Refuse
                } else {
                    MissingGateMode::Add
                },
                ..Default::default()
            },
            ..Default::default()
        };
        scarab_project::effective_protection(&rules, None)
    }

    /// `p`, whose approvers are all people, as the checkpoints read it.
    fn people(p: &EffectiveProtection) -> ApproverRules {
        ApproverRules::new(p.clone(), Default::default())
    }

    /// The approver set a gate released under `p` recorded.
    fn recorded(p: &ApproverRules) -> (Vec<String>, Option<u32>) {
        match p.deploy_needs("refs/heads/main") {
            Some(DeployNeeds::Approval { approver_set, .. }) => approver_set,
            _ => panic!("no approvers"),
        }
    }

    #[test]
    fn the_release_rules_hold_for_approvals_then_for_the_timer() {
        let mut p = protection(&["amy", "bo"], false);
        p.wait_timer_s = 60;
        let p = people(&p);
        let facts = |approvals: &[String], now_ms| {
            gate_release(GateReleaseFacts {
                git_ref: "refs/heads/main",
                protection: &p,
                approvals,
                wait_began_ms: 1_000,
                now_ms,
            })
        };
        let one = facts(&["amy".to_string()], 2_000);
        assert_eq!(one.result.policy_id, GATE_RELEASE_ID);
        assert!(
            matches!(&one.result.outcome, PolicyOutcome::Requires { messages }
            if messages[0].contains("`bo`"))
        );
        assert_eq!(one.met, None);

        let both = ["amy".to_string(), "bo".to_string()];
        let early = facts(&both, 2_000);
        assert!(matches!(
            early.result.outcome,
            PolicyOutcome::Requires { .. }
        ));
        assert_eq!(early.met.as_ref().unwrap().release_at, 61_000);
        let late = facts(&both, 61_000);
        assert_eq!(late.result.outcome, PolicyOutcome::Passed);
    }

    const UNGATED: &str = r#"
environment: prod
steps:
  - { id: build, image: busybox }
  - { id: ship, image: busybox, deploy: true, needs: [build] }
"#;

    #[test]
    fn the_gate_requirement_names_itself_in_its_result() {
        let ir = scarab_pipeline::compile_yaml(UNGATED).unwrap();
        let added = gate_requirement(
            &ir,
            "prod",
            Some(&protection(&["amy"], false)),
            &GuardedOff::none(),
        );
        let r = added.result.expect("applies");
        assert_eq!(r.policy_id, GATE_REQUIREMENT_ID);
        assert_eq!(
            r.outcome,
            PolicyOutcome::GateAdded {
                gate: ag::ADDED_GATE_ID.into(),
                fronts: vec!["ship".into()]
            }
        );
        assert!(added.refusal.is_none());
        assert!(added.ir.steps.iter().any(|s| s.id == ag::ADDED_GATE_ID));

        let refused = gate_requirement(
            &ir,
            "prod",
            Some(&protection(&["amy"], true)),
            &GuardedOff::none(),
        );
        assert!(matches!(
            refused.result.unwrap().outcome,
            PolicyOutcome::Denied { .. }
        ));
        assert!(refused.refusal.unwrap().contains("refuses such a Run"));

        let none = gate_requirement(
            &ir,
            "prod",
            Some(&protection(&[], false)),
            &GuardedOff::none(),
        );
        assert!(
            none.result.is_none(),
            "no approvers: the rule does not apply"
        );
    }

    /// ADR-0091 §2: a Run whose Environment approval gate has an
    /// `approve_when` is refused, naming the gate, with or without
    /// approvers. A conditioned gate with no authority-using Step after it
    /// is a plain gate and keeps its condition.
    #[test]
    fn a_condition_on_an_environment_approval_gate_refuses_the_run() {
        let conditioned = r#"
environment: prod
steps:
  - { id: build, image: busybox, results: [ok] }
  - { id: check, needs: [build], gate: { kind: manual, approve_when: "outputs.build.ok == true" } }
  - { id: ship, image: busybox, deploy: true, needs: [check] }
  - { id: docs, needs: [build], gate: { kind: manual, approve_when: "true" } }
"#;
        let ir = scarab_pipeline::compile_yaml(conditioned).unwrap();
        for approvers in [&["amy"][..], &[]] {
            let decided = gate_requirement(
                &ir,
                "prod",
                Some(&protection(approvers, false)),
                &GuardedOff::none(),
            );
            let refusal = decided.refusal.expect("refused");
            assert_eq!(
                refusal,
                "gate `check` has `gate.approve_when`, but Step `ship` after it uses environment \
                 `prod`'s authority (a Step counts even when its `when:` leaves it out of the \
                 Run), so it is the Environment's approval gate and only its approvers decide \
                 it; remove `approve_when` from it"
            );
            assert!(matches!(
                decided.result.expect("recorded").outcome,
                PolicyOutcome::Denied { .. }
            ));
        }
        let plain = conditioned.replace(
            "  - { id: ship, image: busybox, deploy: true, needs: [check] }\n",
            "",
        );
        let ir = scarab_pipeline::compile_yaml(&plain).unwrap();
        let decided = gate_requirement(
            &ir,
            "prod",
            Some(&protection(&["amy"], false)),
            &GuardedOff::none(),
        );
        assert_eq!(decided.refusal, None);

        // A library's gate cannot be edited in the Pipeline: the refusal
        // says to put a gate of the Pipeline's own before the Step.
        let mut ir = scarab_pipeline::compile_yaml(conditioned).unwrap();
        let check = ir.steps.iter_mut().find(|s| s.id == "check").unwrap();
        check.origin = vec![scarab_pipeline::OriginEntry {
            kind: scarab_pipeline::OriginKind::Library,
            name: "acme/release".into(),
            source: None,
            content_hash: String::new(),
        }];
        let decided = gate_requirement(
            &ir,
            "prod",
            Some(&protection(&["amy"], false)),
            &GuardedOff::none(),
        );
        let refusal = decided.refusal.expect("refused");
        assert!(
            refusal.starts_with("gate `check` (from library `acme/release`) has"),
            "{refusal}"
        );
        assert!(
            refusal.ends_with(
                "put a `gate: manual` of the Pipeline's own before Step `ship`, or leave the \
                 Environment out of the Run"
            ),
            "{refusal}"
        );
    }

    /// c2f97b4 (C-06): one released, fresh approval gate upstream admits
    /// the Step; an older gate further up does not refuse it. With none
    /// qualifying, the refusal names the gate latest in the Pipeline.
    #[test]
    fn one_fresh_approval_gate_upstream_admits_the_step() {
        let p = people(&protection(&["amy"], false));
        let day_ms = 24 * 3600 * 1000;
        let now_ms = 3 * day_ms;
        let gate = |id: &str, released_at| UpstreamGateFacts {
            gate: id.to_string(),
            released_at,
            met: Some(recorded(&p)),
            approvals: None,
            asked: AskedBy::default(),
            uncounted: vec![],
        };
        let check = |gates: &[UpstreamGateFacts]| {
            launch_recheck(LaunchFacts {
                environment: "prod",
                git_ref: "refs/heads/main",
                protection: &p,
                step: "deploy",
                uses: Some(EnvironmentUse::NeedsApproval),
                approval_gates: gates,
                now_ms,
            })
        };
        let fresh = check(&[
            gate("qa", Some(now_ms - 2 * day_ms)),
            gate("prod-gate", Some(now_ms - 60_000)),
        ]);
        assert_eq!(fresh.refusal, None);
        assert_eq!(fresh.result.unwrap().outcome, PolicyOutcome::Passed);

        let stale = check(&[gate("qa", Some(now_ms - 60_000)), gate("prod-gate", None)]);
        assert_eq!(stale.refusal, None, "the fresh QA gate is enough");

        let none = check(&[
            gate("qa", Some(now_ms - 2 * day_ms)),
            gate("prod-gate", None),
        ]);
        let r = none.refusal.expect("no gate qualifies");
        assert!(
            r.contains("`prod-gate`") && r.contains("has not released"),
            "{r}"
        );
    }

    /// A Step the stored pipeline does not describe (`uses:
    /// None`) is refused before approval, as the approve route refuses on
    /// the same condition (flow audit 0.14.0 L18). A Step known not to use
    /// the authority still launches, with `env=none`.
    /// Kills: an unknown Step treated as one that uses no authority.
    #[test]
    fn a_step_the_pipeline_does_not_describe_is_refused_before_approval() {
        let p = people(&protection(&["amy"], false));
        let check = |uses| {
            launch_recheck(LaunchFacts {
                environment: "prod",
                git_ref: "refs/heads/main",
                protection: &p,
                step: "deploy",
                uses,
                approval_gates: &[],
                now_ms: 0,
            })
        };
        let unknown = check(None);
        assert!(unknown.before_approval);
        assert!(unknown.refusal.is_some(), "{unknown:?}");
        let plain = check(Some(EnvironmentUse::Nothing));
        assert_eq!((plain.refusal, plain.before_approval), (None, true));
    }

    /// Review round 2 (red team): a Step that does not use the
    /// Environment's authority is never refused, but it gets its cloud
    /// identities only when an approval gate upstream
    /// passes the checks an authority Step's launch makes: released, within
    /// the maximum approval age, the approver set unchanged, the ref still
    /// allowed.
    #[test]
    fn cloud_identities_need_a_qualifying_gate_for_any_step() {
        let p = protection(&["amy"], false);
        let day_ms = 24 * 3600 * 1000;
        let now_ms = 3 * day_ms;
        let gate = |released_at, met: (Vec<String>, Option<u32>)| {
            vec![UpstreamGateFacts {
                gate: "approve".to_string(),
                released_at,
                met: Some(met),
                approvals: None,
                asked: AskedBy::default(),
                uncounted: vec![],
            }]
        };
        let check = |p: &EffectiveProtection, git_ref, gates: &[UpstreamGateFacts]| {
            launch_recheck(LaunchFacts {
                environment: "prod",
                git_ref,
                protection: &people(p),
                step: "cloud",
                uses: Some(EnvironmentUse::Nothing),
                approval_gates: gates,
                now_ms,
            })
        };
        let main = "refs/heads/main";
        let fresh = gate(Some(now_ms - 60_000), p.approver_set());
        let ok = check(&p, main, &fresh);
        assert_eq!((ok.refusal, ok.before_approval), (None, false), "fresh");

        let mut cases = vec![
            ("unreleased", check(&p, main, &gate(None, p.approver_set()))),
            (
                "stale",
                check(&p, main, &gate(Some(now_ms - 2 * day_ms), p.approver_set())),
            ),
            (
                "approvers changed",
                check(
                    &p,
                    main,
                    &gate(Some(now_ms - 60_000), (vec!["bo".into()], None)),
                ),
            ),
            ("no gate", check(&p, main, &[])),
        ];
        let release_only = scarab_project::effective_protection(
            &EnvironmentProtectionRules {
                approvers: vec!["amy".into()],
                allowed_refs: vec!["refs/heads/release".into()],
                ..Default::default()
            },
            None,
        );
        cases.push(("ref disallowed", check(&release_only, main, &fresh)));
        for (case, c) in cases {
            assert!(c.before_approval, "{case}: the subject is env=none");
            assert_eq!(c.refusal, None, "{case}: the Step is not refused");
        }
    }

    /// Flow audit B5: with no approvers, the ref is checked again. A ref
    /// still allowed records nothing; one no longer allowed refuses a Step
    /// that uses the authority, with the words the approvers case uses, and
    /// gives any other Step the `env=none` subject.
    #[test]
    fn with_no_approvers_a_ref_no_longer_allowed_is_refused() {
        let main_only = scarab_project::effective_protection(
            &EnvironmentProtectionRules {
                allowed_refs: vec!["refs/heads/main".into()],
                ..Default::default()
            },
            None,
        );
        let main_only = people(&main_only);
        use EnvironmentUse::{BeforeApproval, NeedsApproval, Nothing};
        let check = |git_ref, uses| {
            launch_recheck(LaunchFacts {
                environment: "staging",
                git_ref,
                protection: &main_only,
                step: "ship",
                uses: Some(uses),
                approval_gates: &[],
                now_ms: 0,
            })
        };
        assert_eq!(
            check("refs/heads/main", NeedsApproval),
            LaunchCheck {
                result: None,
                refusal: None,
                before_approval: false,
            }
        );
        let refused = check("refs/heads/feature/x", NeedsApproval);
        assert_eq!(
            refused.refusal.as_deref(),
            Some("ref `refs/heads/feature/x` is no longer allowed to deploy to environment `staging`")
        );
        assert!(refused.result.is_some(), "the decision names the rule");
        let other = check("refs/heads/feature/x", Nothing);
        assert_eq!((other.refusal, other.before_approval), (None, true));
        let plan = check("refs/heads/feature/x", BeforeApproval);
        assert_eq!(
            plan.refusal, refused.refusal,
            "the ref still has to be allowed"
        );
    }

    /// ADR 0107: with approvers and no gate upstream, a Step that uses only
    /// cloud identities usable before approval launches, still counted as
    /// before approval (its cache scope and registry credential follow that),
    /// while one that needs an approval is refused. On a ref no longer allowed
    /// it is refused too, and for the ref, not for a gate it does not need.
    /// Kills: skipping the ref with the approval, so that taking a ref off the
    /// Environment leaves it the role.
    #[test]
    fn a_step_usable_before_approval_still_needs_an_allowed_ref() {
        use EnvironmentUse::{BeforeApproval, NeedsApproval};
        let p = people(&scarab_project::effective_protection(
            &EnvironmentProtectionRules {
                approvers: vec!["amy".into()],
                allowed_refs: vec!["refs/heads/main".into()],
                ..Default::default()
            },
            None,
        ));
        let check = |git_ref, uses| {
            launch_recheck(LaunchFacts {
                environment: "prod",
                git_ref,
                protection: &p,
                step: "plan",
                uses: Some(uses),
                approval_gates: &[],
                now_ms: 0,
            })
        };
        let plan = check("refs/heads/main", BeforeApproval);
        assert_eq!((plan.refusal, plan.before_approval), (None, true));
        assert!(check("refs/heads/main", NeedsApproval).refusal.is_some());
        let moved = check("refs/heads/feature/x", BeforeApproval);
        assert_eq!(
            moved.refusal.as_deref(),
            Some("ref `refs/heads/feature/x` is no longer allowed to deploy to environment `prod`")
        );
    }

    /// Where self-approval is refused and there are no approvers, a Step with no
    /// gate in front of it launches as before. Behind one, somebody who did not
    /// ask must have approved one of them, and a Step that already runs
    /// (`approvals: None`) is not asked.
    /// Kills: an Environment nobody approves for made unusable by the setting,
    /// and a running deploy that loses its credentials when it is turned on.
    #[test]
    fn with_no_approvers_only_a_gate_in_front_is_judged_by_who_asked() {
        let mut p = protection(&[], false);
        p.approval_gate.self_approval = scarab_project::SelfApproval::Refuse;
        let p = people(&p);
        let amy = AskedBy {
            people: vec![scarab_project::Asker {
                ids: ["amy".to_string()].into(),
                shown: "amy".into(),
            }],
            unknown: false,
        };
        let gate = |by: Option<&str>| UpstreamGateFacts {
            gate: "approve".into(),
            released_at: Some(1_000),
            met: None,
            approvals: by.map(|b| vec![b.to_string()]),
            asked: amy.clone(),
            uncounted: vec![],
        };
        let refused = |gates: &[UpstreamGateFacts]| {
            let launch = launch_recheck(LaunchFacts {
                environment: "prod",
                git_ref: "refs/heads/main",
                protection: &p,
                step: "deploy",
                uses: Some(EnvironmentUse::NeedsApproval),
                approval_gates: gates,
                now_ms: 2_000,
            });
            launch.refusal.is_some()
        };
        assert!(!refused(&[]));
        assert!(!refused(&[gate(Some("bob"))]));
        assert!(!refused(&[gate(None)]));
        assert!(!refused(&[gate(Some("bob")), gate(Some("amy"))]));
        assert!(refused(&[gate(Some("amy"))]));
    }

    /// ADR-0098 §5: at a launch and at the wait timer's release, people who
    /// approved through a member group must still be in it. A list of people
    /// is judged as before. A launch takes any gate upstream that passes, so
    /// a later one whose approver left does not refuse what an earlier one
    /// admits. A look at a running Step (`approvals: None`) does not ask.
    #[test]
    fn an_approver_who_left_the_group_admits_nothing_later() {
        const G: &str = "~g_00000000000000000000000000000001";
        let rules = |approvers: &[&str], members: &[&str], last_known: Option<&[&str]>| {
            let ids = |x: &[&str]| x.iter().map(|m| m.to_string()).collect();
            ApproverRules::new(
                protection(approvers, false),
                [(
                    G.to_string(),
                    scarab_project::ApproverGroup {
                        name: "platform".into(),
                        people: ids(members),
                        unread: last_known.map(|l| scarab_project::UnreadGroup {
                            last_known: ids(l),
                            why: "Scarab last read `platform` 74 min ago".into(),
                        }),
                    },
                )]
                .into(),
            )
        };
        let gate = |p: &ApproverRules, id: &str, by: Option<&str>| UpstreamGateFacts {
            gate: id.into(),
            released_at: Some(1_000),
            met: Some(recorded(p)),
            approvals: by.map(|b| vec![b.to_string()]),
            asked: AskedBy::default(),
            uncounted: vec![],
        };
        let launch = |p: &ApproverRules, gates: &[UpstreamGateFacts]| {
            launch_recheck(LaunchFacts {
                environment: "prod",
                git_ref: "refs/heads/main",
                protection: p,
                step: "deploy",
                uses: Some(EnvironmentUse::NeedsApproval),
                approval_gates: gates,
                now_ms: 2_000,
            })
            .refusal
        };
        let release = |p: &ApproverRules, by: &str| {
            release_recheck(ReleaseFacts {
                environment: "prod",
                git_ref: "refs/heads/main",
                protection: p,
                gate: "approve",
                met: &recorded(p),
                wait_began_ms: Some(0),
                counted: &[by.to_string()],
                uncounted: &[],
                now_ms: 2_000,
            })
        };
        let left = "no longer meet its rules: missing required approval from a member of \
                    `platform`";
        #[rustfmt::skip]
        let cases = [
            ("still in the group", rules(&[G], &["bob"], None), None),
            ("left the group", rules(&[G], &["cid"], None), Some(left)),
            ("the group is empty now", rules(&[G], &[], None), Some("which has no members")),
            ("not read for an hour", rules(&[G], &[], Some(&["bob"])), Some("74 min ago; rerun the gate for a fresh approval")),
            ("not in the group when last read", rules(&[G], &[], Some(&["cid"])), Some(left)),
            ("listed by name beside it", rules(&["bob"], &[], None), None),
        ];
        for (what, p, refused) in cases {
            for (at, why) in [
                ("launch", launch(&p, &[gate(&p, "approve", Some("bob"))])),
                ("release", release(&p, "bob")),
            ] {
                match (refused, why) {
                    (None, why) => assert_eq!(why, None, "{what}, {at}"),
                    (Some(says), Some(why)) => {
                        assert!(
                            why.contains(says) && why.contains("rerun"),
                            "{what}, {at}: {why}"
                        )
                    }
                    (Some(_), None) => panic!("{what}, {at}: not refused"),
                }
            }
        }

        let p = rules(&[G], &["cid"], None);
        let earlier = gate(&p, "qa", Some("cid"));
        assert_eq!(launch(&p, &[earlier, gate(&p, "prod", Some("bob"))]), None);
        assert_eq!(
            launch(&p, &[gate(&p, "prod", None)]),
            None,
            "already running"
        );
    }
}
