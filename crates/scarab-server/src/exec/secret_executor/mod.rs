//! `SecretInjectingExecutor` — a launch-time secret-injection decorator (ADR-0037).
//!
//! Secret resolution needs the [`SecretProvider`] *and* the [`LogService`]
//! redactor (both server-layer), but injection must land in the Pod's env, which
//! happens in the executor at launch — across the ADR-0004 outbox boundary where
//! only ids travel. This decorator bridges that: it wraps the real [`Executor`],
//! and just before `launch` it resolves the step's declared secret keys against
//! the run's deploy-context scope (`env → repo → org` inheritance), registers the
//! values with the redactor, and hands them to the executor in
//! `spec.resolved_secrets`, which mounts each one as a file under
//! `/scarab/secrets/`. Resolved values are never persisted — they exist only in
//! the launch call. The secrets a person typed for the Run (ADR 0108) are
//! opened from its own rows and handed over the same way.
//!
//! A fork-PR run (its deploy context's `locked_out` flag) receives no secrets. A
//! run without a deploy context (ordinary CI) resolves nothing here. Either
//! way, and for a cloud identity withheld, the launch says so
//! ([`crate::exec::withheld`]).
//!
//! With the Environment governance store wired, **every** launch of a step in a
//! deploy-context run is **re-admitted**: the Environment must still exist and
//! still admit the run's Project (ADR-0071 §2). Admission at Run creation is
//! not enough on its own — a long Run outlives an admin withdrawing
//! eligibility, and a rerun or retry of an old Run launches again long after.
//! It is not limited to steps that carry a credential: a step with no secret
//! and no cloud identity can still carry admitted `privileged` /
//! `add_capabilities` / `k8s_overlay` grants, which are Environment authority
//! too, so each launch also checks them against the Project's privilege grant
//! as it stands then: a grant an admin narrowed after Run creation holds back
//! a rerun of the old Run. A refusal is [`ExecError::Refused`], which the
//! scheduler turns into a `Config` step failure carrying the reason. The same
//! check holds a gate the scheduler would release on its own verdict (a timer
//! that passed): the gate fails with the reason ([`Executor::gate_refusal`]).

pub(crate) mod sealed_inputs;

use std::sync::Arc;

use async_trait::async_trait;
use scarab_engine::ports::{ExecHandle, ExecState, Executor, IdentityRefresh, LogChunks};
use scarab_engine::{Db, ExecError, InfraCondition, LaunchHold, StepRun, StepSpec};
use scarab_secrets::{SecretProvider, SecretScope};

use crate::base::approvers::approval_standing::{ApproverStandingStores, RecordedApprovals};
use crate::base::approvers::asked_by::{asked_at_gate, RecordedAsk};
use crate::exec::cloud_identity::{NotAdmitted, Occasion};
use crate::exec::library_identity;
use crate::exec::withheld::{self, attempt_number};
use crate::logs::LogService;
use sealed_inputs::{NotOpened, OpenedSecrets};

/// Wraps an [`Executor`], resolving a step's declared secrets and the
/// cloud identities it asks for (ADR-0090) at launch time.
pub struct SecretInjectingExecutor {
    inner: Arc<dyn Executor>,
    db: Arc<dyn Db>,
    secrets: Arc<dyn SecretProvider>,
    /// Opens the secrets typed for a Run ([`with_sealer`](Self::with_sealer)).
    sealer: Option<Arc<dyn scarab_secrets::Sealer>>,
    logs: Arc<LogService>,
    /// Org Environment governance (ADR-0071). `None` = no launch-time
    /// re-check (a hand-built executor; `main.rs` wires it).
    governance: Option<Arc<dyn scarab_project::EnvironmentGovernanceStore>>,
    /// Installed libraries and yanks (ADR-0076 §6). `None` = no launch-time
    /// yank check (a hand-built executor; `main.rs` wires it).
    libraries: Option<Arc<dyn scarab_policy::library::LibraryStore>>,
    /// What an approval's age is measured to at launch.
    clock: Arc<dyn scarab_engine::Clock>,
    /// The `step.admit` Policies (ADR-0075 §3) and where decisions are
    /// recorded. `None` = the Environment's built-in re-check only, nothing
    /// recorded.
    policies: Option<Arc<dyn scarab_policy::store::PolicyStore>>,
    /// Principals: a recorded approver set compares as ids (ADR-0080 §3).
    /// `None` compares the strings as stored.
    identities: Option<Arc<dyn scarab_identity::IdentityStore>>,
    /// The groups an Environment's approvers may name, and the org security
    /// log ([`with_member_groups`](Self::with_member_groups)).
    member_groups: Option<(
        Arc<dyn scarab_identity::MemberGroupStore>,
        Arc<dyn scarab_identity::OrgSecurityEventLog>,
    )>,
    /// The forge teams approvers may name
    /// ([`with_forge_teams`](Self::with_forge_teams)).
    forge_teams: Option<Arc<crate::base::approvers::forge_teams::ForgeTeams>>,
    /// Where whether an approval still counts at a timer release, and at a
    /// launch behind a group's approval, is read from: role bindings, the owners entries and the org security log.
    /// `None` (authentication off, or a hand-built executor) counts every
    /// approval of an approver on the list.
    approver_standing: Option<ApproverStandingStores>,
    /// Cloud identities (ADR-0090). `None` (a server with no signer for them,
    /// or a hand-built executor) withholds every identity a Step asks for.
    cloud_identities: Option<crate::exec::cloud_identity::CloudIdentityLaunch>,
    /// Plugin installations and their connections: a plugin gate whose
    /// chosen connection is no longer bound opens no wait. `None` (a
    /// hand-built executor) checks nothing.
    plugins: Option<Arc<dyn scarab_plugin::PluginStore>>,
    /// What each launch gives a Step, recorded on its Run.
    given: withheld::GivenLog,
}

/// What the launch decorators learn from a Step's admission.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StepAdmission {
    /// No Environment approval gate upstream of the Step admits it now, in
    /// an Environment with approvers (none released, or none that did is
    /// within the maximum approval age, with the approver set unchanged, on
    /// a ref still allowed), or the Run's ref is no longer allowed in an
    /// Environment with none (ADR-0075 §3): it gets no cloud identity
    /// credentials but those usable before approval (ADR 0107), and it keeps
    /// its ref's cache scope.
    pub(crate) before_approval: bool,
    /// The id of the Environment that admitted the Step, read with the
    /// rules it was admitted by: what a cloud identity's credential names
    /// (ADR-0090). `None` in a Run no Environment governs, and where the
    /// Environment is not checked at launch (no governance store).
    pub(crate) environment: Option<scarab_project::EnvironmentId>,
}

/// Why `spec` may not launch with the privileges Run creation admitted into
/// it, judged against the Project's privilege grant in `environment` as it
/// stands now (ADR-0071 §8), or `None` when it may. `privileged` and added
/// capabilities must still be granted to the image's digest; a raw
/// `k8s_overlay` must still be permitted. `run_as_root` is self-service and
/// never re-checked. `spec.image` is the rendered image, which is what the
/// digest whitelist matches.
pub(crate) fn launch_grant_refusal(
    environment: &str,
    grant: Option<&scarab_project::EnvironmentProjectPrivilegeGrant>,
    spec: &StepSpec,
    locked_out: bool,
) -> Option<String> {
    use scarab_project::{EnvironmentProjectPrivilegeGrant, GrantRequest};

    if spec.privileged || !spec.add_capabilities.is_empty() {
        let req = GrantRequest {
            run_as_root: false,
            add_capabilities: spec.add_capabilities.clone(),
            privileged: spec.privileged,
        };
        if let Err(violations) =
            EnvironmentProjectPrivilegeGrant::admit_grants(grant, &req, &spec.image, locked_out)
        {
            return Some(format!(
                "the step's privileges are no longer granted in environment `{environment}`: {}",
                violations.join("; ")
            ));
        }
    }
    if spec.k8s_overlay.is_some() && !EnvironmentProjectPrivilegeGrant::permits_k8s_overlay(grant) {
        return Some(format!(
            "the step's raw `k8s_overlay` is no longer permitted in environment `{environment}`"
        ));
    }
    None
}

/// Which `step.admit` decision a check acts on (ADR-0075 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmitDecision {
    /// A launch's: recorded once per Attempt, and a redelivered launch acts
    /// on the one recorded.
    Attempt,
    /// A refresh's look at the Step as things stand now (ADR-0090): nothing
    /// is recorded, and a recorded decision does not stand in for it, so
    /// an approval that went stale since the launch counts.
    Now,
}

/// Refuse when `step`'s run is a deploy whose Environment is gone or no
/// longer admits its Project (ADR-0071 §2), when `spec` (given at a Step's
/// launch) carries privileges the Project's grant there no longer allows
/// ([`launch_grant_refusal`]), or when the `step.admit` decision denies it
/// ([`step_admit`]): the Environment's launch-time re-check, then the org's
/// and Project's `step.admit` Policies when `policies` is wired. A run with
/// no deploy context is judged by those Policies alone, and admitted when
/// there is none. Shared by the launch decorators, so each makes the check
/// before it uses a credential. `now_ms` is what an approval's age is
/// measured to; `decision` says whether the `step.admit` decision is the
/// Attempt's or a look at the Step now.
// Wiring seam: each input is a distinct store or fact of the check.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ensure_deploy_still_admitted(
    db: &dyn Db,
    governance: &dyn scarab_project::EnvironmentGovernanceStore,
    policies: Option<&dyn scarab_policy::store::PolicyStore>,
    recorded: RecordedApprovals<'_>,
    step: &StepRun,
    spec: Option<&StepSpec>,
    now_ms: i64,
    decision: AdmitDecision,
) -> Result<StepAdmission, ExecError> {
    let run = &step.run;
    let Some(ctx) = db
        .run_deploy_context(run)
        .await
        .map_err(|e| ExecError::Other(e.to_string()))?
    else {
        // No Environment governs the Run: no built-in rule applies, but the
        // org's and Project's `step.admit` Policies do.
        let Some(policies) = policies else {
            return Ok(StepAdmission::default());
        };
        let Some((org, project)) = db
            .run_tenant(run)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?
        else {
            // No Project: no Policy can match.
            return Ok(StepAdmission::default());
        };
        return step_admit(
            db,
            Some(policies),
            recorded,
            (&org, &project),
            None,
            step,
            now_ms,
            decision,
        )
        .await;
    };
    let refusal = match governance
        .deploy_governance(&ctx.org, &ctx.project, &ctx.environment)
        .await
        .map_err(|e| ExecError::Other(format!("environment governance store: {e}")))?
    {
        Some(g) if g.eligible => {
            if let Some(refusal) = spec.and_then(|spec| {
                launch_grant_refusal(
                    &ctx.environment,
                    g.privilege_grant.as_ref(),
                    spec,
                    ctx.locked_out,
                )
            }) {
                return Err(ExecError::Refused(refusal));
            }
            let protection = g.effective_protection();
            let tenant = (ctx.org.as_str(), ctx.project.as_str());
            let admission = step_admit(
                db,
                policies,
                recorded,
                tenant,
                Some((&ctx, &protection)),
                step,
                now_ms,
                decision,
            )
            .await?;
            return Ok(StepAdmission {
                environment: Some(g.environment.id.clone()),
                ..admission
            });
        }
        Some(_) => format!(
            "project `{}` is no longer eligible to deploy to environment `{}` in org `{}`; \
             its credentials are not released (ADR-0071)",
            ctx.project, ctx.environment, ctx.org
        ),
        None => format!(
            "environment `{}` no longer exists in org `{}`; its credentials are not \
             released (ADR-0071)",
            ctx.environment, ctx.org
        ),
    };
    Err(ExecError::Refused(refusal))
}

/// The stored pipeline of `run`, or `None` for a Run that has none (one
/// seeded by hand). One that does not decode is a refusal: what its Steps
/// may do cannot be judged.
async fn stored_pipeline(
    db: &dyn Db,
    run: &scarab_engine::RunId,
) -> Result<Option<scarab_pipeline::PipelineIr>, ExecError> {
    let Some(ir) = db
        .run_ir(run)
        .await
        .map_err(|e| ExecError::Other(e.to_string()))?
    else {
        return Ok(None);
    };
    serde_json::from_value(ir).map(Some).map_err(|e| {
        ExecError::Refused(format!(
            "the Run's stored pipeline cannot be read ({e}), so whether this step may use its \
             Environment's authority cannot be checked"
        ))
    })
}

/// The `step.admit` decision for one launch of `step` (ADR-0075 §3,
/// ADR-0078 §6), made by the engine: its built-in launch-time re-check
/// ([`launch_recheck`](scarab_policy::environment_rules::launch_recheck))
/// when an Environment governs the Run (`governed`: its deploy context and
/// effective rules now, whose approvers and recorded approvals `recorded`
/// reads), and, when `policies` is wired, the `step.admit`
/// Policies of the Run's org and Project (`tenant`), governed or not. The
/// Attempt's decision is recorded once per Attempt (insert-if-absent), and
/// a launch that finds one recorded acts on that one; a look at the Step
/// now ([`AdmitDecision::Now`]) records nothing and acts on itself.
// Wiring seam: each input is a distinct store or fact of the decision.
#[allow(clippy::too_many_arguments)]
async fn step_admit(
    db: &dyn Db,
    policies: Option<&dyn scarab_policy::store::PolicyStore>,
    recorded: RecordedApprovals<'_>,
    tenant: (&str, &str),
    governed: Option<(
        &scarab_engine::DeployContext,
        &scarab_project::EffectiveProtection,
    )>,
    step: &StepRun,
    now_ms: i64,
    use_of: AdmitDecision,
) -> Result<StepAdmission, ExecError> {
    use scarab_policy::environment_rules::{
        launch_recheck, LaunchCheck, LaunchFacts, UpstreamGateFacts,
    };
    use scarab_policy::policy::Checkpoint;

    let approvers = recorded.approvers;
    let identities = approvers.identities;
    let (org, project) = tenant;
    let stored = match policies {
        Some(p) => p
            .effective(org, Some(project), Checkpoint::StepAdmit)
            .await
            .map_err(|e| ExecError::Other(format!("policy store: {e}")))?,
        None => Vec::new(),
    };
    // Nothing applies: no approvers, a ref still allowed (flow audit B5: an
    // Environment with no approvers checks its allowed refs again too), no
    // Policy. The stored pipeline is not read, as it was not before.
    let has_approvers = governed.is_some_and(|(_, p)| !p.approvers.is_empty());
    // A look at a running Step does not ask again whether its approver is
    // still in a group, so it reads none.
    let asks_members = use_of == AdmitDecision::Attempt
        && governed.is_some_and(|(_, p)| {
            p.approvers
                .iter()
                .any(|a| scarab_identity::names_a_group(a))
        });
    // Nor whether that approver asked for the Run (ADR 0112).
    let asks_who_asked = use_of == AdmitDecision::Attempt
        && governed.is_some_and(|(_, p)| p.refuses_self_approval());
    let ref_disallowed = governed.is_some_and(|(ctx, p)| !p.ref_allowed(&ctx.git_ref));
    if !has_approvers && !ref_disallowed && !asks_who_asked && stored.is_empty() {
        return Ok(StepAdmission::default());
    }
    let ir = stored_pipeline(db, &step.run).await?;
    let id = &step.step.0;
    let spec = ir
        .as_ref()
        .and_then(|ir| ir.steps.iter().find(|s| s.id == *id).map(|s| (ir, s)));
    // A Run no Environment governs has no Environment approval gate.
    let gates: Vec<UpstreamGateFacts> = match ir.as_ref().zip(governed) {
        Some((ir, (ctx, _))) => {
            let gates = scarab_policy::approval_gate::upstream_approval_gates(ir, id);
            let events = if gates.is_empty() {
                Vec::new()
            } else {
                db.events(&step.run)
                    .await
                    .map_err(|e| ExecError::Other(e.to_string()))?
            };
            let started = if asks_who_asked && !gates.is_empty() {
                db.run_trigger_record(&step.run)
                    .await
                    .map_err(|e| ExecError::Other(e.to_string()))?
            } else {
                None
            };
            let mut facts = Vec::with_capacity(gates.len());
            for g in &gates {
                let gate = scarab_engine::StepId(g.id.clone());
                // A gate released before ADR-0080 recorded handles: compared
                // as ids, the set it met is still the set now.
                let met = match scarab_engine::environment_approval_met(&events, &gate) {
                    Some(m) => Some((
                        crate::base::people::canonical_approver_set(identities, &m.approvers).await,
                        m.required,
                    )),
                    None => None,
                };
                // The list a wait timer's release counts: without it, an
                // approval that stopped counting would let the launch through.
                let (approvals, uncounted) = if asks_members {
                    let counted = recorded.counted(&events, &gate, ctx).await;
                    let (counted, uncounted) = counted.map_err(ExecError::Other)?;
                    (Some(counted), uncounted)
                } else if asks_who_asked {
                    // As recorded: a list of people does not ask at a launch
                    // whether each still holds Write.
                    let given = scarab_engine::gate_approvers(&events, &gate);
                    let given = crate::base::people::canonical_ids(identities, &given).await;
                    (Some(given), Vec::new())
                } else {
                    (None, Vec::new())
                };
                let asked = if asks_who_asked {
                    RecordedAsk::at_gate(started.as_ref(), &events, &gate, Some(&step.step))
                        .people(identities)
                        .await
                        .map_err(ExecError::Other)?
                } else {
                    scarab_project::AskedBy::default()
                };
                facts.push(UpstreamGateFacts {
                    gate: g.id.clone(),
                    released_at: scarab_engine::gate_released_at(&events, &gate).map(|t| t.0),
                    met,
                    approvals,
                    asked,
                    uncounted,
                });
            }
            facts
        }
        None => Vec::new(),
    };
    // One lookup of the groups for every gate.
    let rules = match governed {
        Some((_, p)) if asks_members => {
            let approvals: Vec<String> = gates
                .iter()
                .flat_map(|g| g.approvals.iter().flatten().cloned())
                .collect();
            let rules = approvers.rules(org, p, &approvals).await;
            Some(rules.map_err(|e| ExecError::Other(format!("the approver groups: {e}")))?)
        }
        Some((_, p)) => Some(approvers.entries(p).await),
        None => None,
    };
    let check = match governed.zip(rules.as_ref()) {
        Some(((ctx, _), rules)) => launch_recheck(LaunchFacts {
            environment: &ctx.environment,
            git_ref: &ctx.git_ref,
            protection: rules,
            step: id,
            uses: spec.map(|(ir, s)| scarab_policy::run_create::environment_use(ir, s)),
            approval_gates: &gates,
            now_ms,
        }),
        None => LaunchCheck {
            result: None,
            refusal: None,
            before_approval: false,
        },
    };
    let admission = StepAdmission {
        before_approval: check.before_approval,
        environment: None,
    };
    let Some(policies) = policies.filter(|_| check.result.is_some() || !stored.is_empty()) else {
        return match check.refusal {
            Some(r) => Err(ExecError::Refused(r)),
            None => Ok(admission),
        };
    };
    // A Policy reads approvers by handle, with the ids beside them (ADR-0080).
    // A group shows by its name, with its id.
    let met_by = gates
        .iter()
        .filter_map(|g| g.met.as_ref())
        .flat_map(|(a, _)| a.iter().map(String::as_str));
    let people = approvers.people(org, met_by, false).await;
    let input = step_admit_input(tenant, governed, step, spec, &gates, &people, now_ms);
    let match_ctx = scarab_policy::evaluate::MatchContext {
        project: project.to_string(),
        environment: governed.map(|(ctx, _)| ctx.environment.clone()),
        // `match.trigger_kinds` is refused outside `run.create`, so this is
        // never read.
        trigger_kind: scarab_policy::run_create::TriggerKind::Manual,
    };
    let builtins: Vec<_> = check.result.into_iter().collect();
    let decision = tokio::task::spawn_blocking(move || {
        scarab_policy::evaluate::evaluate_with_builtins(
            Checkpoint::StepAdmit,
            scarab_policy::step_admit::SCHEMA_VERSION,
            input.as_ref().map_err(String::as_str),
            None,
            &match_ctx,
            &stored,
            builtins,
        )
    })
    .await
    .map_err(|e| ExecError::Other(e.to_string()))?;
    if use_of == AdmitDecision::Now {
        let admission = StepAdmission {
            environment: None,
            before_approval: decision
                .results
                .iter()
                .find(|r| r.policy_id == scarab_policy::environment_rules::LAUNCH_RECHECK_ID)
                .and_then(|r| r.before_approval)
                .unwrap_or(admission.before_approval),
        };
        return match step_admit_refusal(&decision) {
            Some(r) => Err(ExecError::Refused(r)),
            None => Ok(admission),
        };
    }
    let attempt = attempt_number(step);
    let record = scarab_policy::store::DecisionRecord {
        id: uuid::Uuid::now_v7().to_string(),
        org: org.to_string(),
        project: Some(project.to_string()),
        run_id: Some(step.run.0.clone()),
        step_id: Some(id.clone()),
        attempt: Some(attempt),
        decision,
        at: now_ms,
    };
    // One Attempt, one decision (ADR-0075 §3, git-bug 7c2514a): the first
    // decision recorded for the Attempt wins. A redelivered launch (a crash
    // between the decision and the Pod, a lease takeover) finds it and acts
    // on it, so a policy changed in between applies from the next Attempt
    // and the record is what the launch did.
    let acted = match policies.record_decision(&record).await {
        Ok(_) => record.decision,
        Err(scarab_policy::store::PolicyStoreError::Conflict) => policies
            .decisions_for_run(&step.run.0)
            .await
            .map_err(|e| ExecError::Other(format!("policy store: {e}")))?
            .into_iter()
            .find(|r| {
                r.decision.checkpoint == Checkpoint::StepAdmit
                    && r.step_id.as_deref() == Some(id.as_str())
                    && r.attempt == Some(attempt)
            })
            .map(|r| r.decision)
            .ok_or_else(|| {
                ExecError::Other(format!(
                    "policy store: the step.admit decision of step `{id}` attempt {attempt} \
                     is recorded but cannot be read"
                ))
            })?,
        Err(e) => return Err(ExecError::Other(format!("policy store: {e}"))),
    };
    // Whether an approval admits the Step is part of the decision too: the
    // recorded value, so a redelivery keeps the cloud identities and cache scope
    // the first launch had. A record from before the field fell back to this
    // launch's own check.
    let admission = StepAdmission {
        environment: None,
        before_approval: acted
            .results
            .iter()
            .find(|r| r.policy_id == scarab_policy::environment_rules::LAUNCH_RECHECK_ID)
            .and_then(|r| r.before_approval)
            .unwrap_or(admission.before_approval),
    };
    match step_admit_refusal(&acted) {
        Some(r) => Err(ExecError::Refused(r)),
        None => Ok(admission),
    }
}

/// Why a `step.admit` decision refuses the launch, or `None`: the built-in
/// re-check's own words first, as the Step's failure has said them, else
/// each enforced Policy's attributed message.
fn step_admit_refusal(decision: &scarab_policy::decision::PolicyDecision) -> Option<String> {
    use scarab_policy::decision::PolicyOutcome;
    let builtin = decision.results.iter().find_map(|r| match &r.outcome {
        PolicyOutcome::Denied { messages }
            if r.policy_id == scarab_policy::environment_rules::LAUNCH_RECHECK_ID =>
        {
            Some(messages.join("; "))
        }
        _ => None,
    });
    builtin.or_else(|| {
        decision
            .is_denied()
            .then(|| decision.attributed_messages().join("; "))
    })
}

/// The `step.admit` input of one launch; an `Err` names what does not fit
/// the schema, which denies when a Policy applies.
fn step_admit_input(
    (org, project): (&str, &str),
    governed: Option<(
        &scarab_engine::DeployContext,
        &scarab_project::EffectiveProtection,
    )>,
    step: &StepRun,
    spec: Option<(&scarab_pipeline::PipelineIr, &scarab_pipeline::StepSpec)>,
    gates: &[scarab_policy::environment_rules::UpstreamGateFacts],
    people: &crate::base::people::People,
    now_ms: i64,
) -> Result<serde_json::Value, String> {
    use scarab_policy::run_create as rc;
    use scarab_policy::schema::{Capped, Timestamp};
    use scarab_policy::step_admit as sa;

    let (ir, s) = spec.ok_or_else(|| {
        format!(
            "step `{}` is not in the Run's stored pipeline, so a step.admit Policy cannot check it",
            step.step.0
        )
    })?;
    let what = || format!("Step `{}`", s.id);
    let time =
        |ms: i64| Timestamp::from_unix_millis(ms).ok_or(format!("the time {ms} is out of range"));
    let approvals = gates
        .iter()
        .map(|g| {
            let (approvers, required) = g.met.clone().unwrap_or_default();
            let too_many = || format!("gate `{}` lists too many approvers", g.gate);
            Ok(sa::UpstreamApproval {
                gate: g.gate.clone(),
                released_at: g.released_at.map(time).transpose()?,
                approvers: Capped::new(approvers.iter().map(|a| people.name(a)).collect())
                    .ok_or_else(too_many)?,
                approver_ids: Some(Capped::new(people.ids(&approvers)).ok_or_else(too_many)?),
                required: required.map(u64::from),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let input = sa::StepAdmitInput {
        org: rc::Org {
            name: org.to_string(),
        },
        project: rc::Project {
            name: project.to_string(),
        },
        step: sa::AdmittedStep {
            id: s.id.clone(),
            image: s.image.clone(),
            deploy: s.deploy || ir.deploy,
            secrets: rc::capped(
                s.secrets.iter().map(|r| r.name.clone()).collect(),
                &what,
                "secrets",
            )
            .map_err(|e| e.to_string())?,
            env_secrets: Some(
                rc::capped(
                    s.secrets
                        .iter()
                        .filter(|r| r.env)
                        .map(|r| r.name.clone())
                        .collect(),
                    &what,
                    "secrets",
                )
                .map_err(|e| e.to_string())?,
            ),
            secret_inputs: Some(rc::secret_inputs(s, &what).map_err(|e| e.to_string())?),
            identities: Some(
                rc::capped(
                    s.identities.iter().map(|i| i.name.clone()).collect(),
                    &what,
                    "cloud identities",
                )
                .map_err(|e| e.to_string())?,
            ),
            identity_targets: Some(rc::identity_targets(s, &what).map_err(|e| e.to_string())?),
            identities_before_approval: Some(
                rc::identities_before_approval(s, &what).map_err(|e| e.to_string())?,
            ),
            forge_token: s.forge_token.map(|t| match t {
                scarab_pipeline::ForgeToken::Read => rc::ForgeToken::Read,
                scarab_pipeline::ForgeToken::Write => rc::ForgeToken::Write,
            }),
            sandbox: s.sandbox().map(|x| x.as_str().to_string()),
            registry_auth: Some(s.registry_auth.asks()),
            uses_environment_authority: rc::uses_environment_authority(ir, s),
            origin: rc::origin_of(&s.origin, &what).map_err(|e| e.to_string())?,
            allow_failure: s.allow_failure.as_ref().map(admitted_allow_failure),
            check_lane: s.check_lane.clone(),
        },
        attempt: u64::from(attempt_number(step)),
        run: sa::AdmittedRun {
            id: step.run.0.clone(),
            r#ref: governed.map(|(ctx, _)| ctx.git_ref.clone()),
            environment: governed.map(|(ctx, _)| ctx.environment.clone()),
        },
        environment: governed.map(|(ctx, protection)| sa::EnvironmentNow {
            has_approvers: !protection.approvers.is_empty(),
            ref_allowed: protection.ref_allowed(&ctx.git_ref),
            max_approval_age_s: u64::from(protection.approval_gate.max_approval_age_s),
        }),
        approvals: Capped::new(approvals).ok_or("too many approval gates upstream")?,
        time: time(now_ms)?,
    };
    let value = serde_json::to_value(input).map_err(|e| e.to_string())?;
    scarab_policy::schema::check_string_lengths(&sa::schema(), &value).map_err(|e| {
        format!(
            "`{}` is {} bytes, more than the {} a step.admit Policy can check",
            e.path, e.len, e.max
        )
    })?;
    Ok(value)
}

/// A Step's `allow_failure` as a step.admit Policy reads it: the codes it
/// allows, listed in full for `any`.
fn admitted_allow_failure(
    a: &scarab_pipeline::AllowFailure,
) -> scarab_policy::step_admit::AllowFailure {
    let codes: Vec<i64> = (1..=scarab_pipeline::MAX_ALLOWED_EXIT_CODE)
        .filter(|&c| a.allows(c))
        .map(i64::from)
        .collect();
    scarab_policy::step_admit::AllowFailure {
        any: matches!(a.exit_codes, scarab_pipeline::ExitCodes::Any),
        // The codes come from 1 to MAX_ALLOWED_EXIT_CODE, which is the cap.
        exit_codes: scarab_policy::schema::Capped::new(codes)
            .expect("at most MAX_ALLOWED_EXIT_CODE codes"),
    }
}

impl SecretInjectingExecutor {
    pub fn new(
        inner: Arc<dyn Executor>,
        db: Arc<dyn Db>,
        secrets: Arc<dyn SecretProvider>,
        logs: Arc<LogService>,
    ) -> Self {
        Self {
            inner,
            db,
            secrets,
            sealer: None,
            logs,
            governance: None,
            libraries: None,
            clock: Arc::new(crate::base::clock::SystemClock),
            policies: None,
            identities: None,
            member_groups: None,
            forge_teams: None,
            approver_standing: None,
            cloud_identities: None,
            plugins: None,
            given: withheld::GivenLog::default(),
        }
    }

    /// Open the secret inputs a Step names (ADR 0108) with `sealer`, the one
    /// a dispatch sealed them with. Without it such a Step does not launch.
    pub fn with_sealer(mut self, sealer: Arc<dyn scarab_secrets::Sealer>) -> Self {
        self.sealer = Some(sealer);
        self
    }

    /// The secret inputs `spec` names, opened. One that is gone refuses the
    /// launch: no later try finds it.
    async fn open_secret_inputs(
        &self,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<OpenedSecrets, ExecError> {
        OpenedSecrets::of(self.db.as_ref(), self.sealer.as_deref(), &step.run, spec)
            .await
            .map_err(|e| match e {
                NotOpened::Expired => ExecError::Refused(e.to_string()),
                // As a stored secret: a replica with the key can still open it.
                NotOpened::Unreadable { .. } | NotOpened::Db(_) => ExecError::Other(e.to_string()),
            })
    }

    /// Fail a plugin gate at its reach when a connection it chose is no
    /// longer bound (git-bug 5a5a191), instead of opening a wait the plugin
    /// cannot answer.
    pub fn with_plugins(mut self, plugins: Arc<dyn scarab_plugin::PluginStore>) -> Self {
        self.plugins = Some(plugins);
        self
    }

    /// Decide at every launch the cloud identities a Step asks for
    /// (ADR-0090), resolved in `store`. A credential names the forge's id of the
    /// Run's repository while `repositories` records the same one. With no
    /// `signer`, every identity is withheld.
    pub fn with_cloud_identities(
        mut self,
        store: Arc<dyn scarab_cloud_identity::CloudIdentityStore>,
        repositories: Arc<dyn scarab_forge::ForgeConnectionStore>,
        signer: Option<Arc<scarab_cloud_identity::signing::CloudIdentitySigner>>,
    ) -> Self {
        self.cloud_identities = signer.map(|signer| {
            crate::exec::cloud_identity::CloudIdentityLaunch::new(store, repositories, signer)
        });
        self
    }

    /// Serve `certificate` cloud identities (ADR-0090) through `exchanger`,
    /// which asks the plugin that serves each for the Step's credential.
    /// Without it, every one is withheld. Call after
    /// [`with_cloud_identities`](Self::with_cloud_identities).
    pub fn with_step_credentials(
        mut self,
        exchanger: Arc<crate::exec::step_credential::StepCredentialExchanger>,
    ) -> Self {
        self.cloud_identities = self
            .cloud_identities
            .take()
            .map(|launch| launch.with_step_credentials(exchanger));
        self
    }

    /// Count an approval at a timer release only while its approver holds
    /// Write on the Project (a binding in `rbac`, or one of the `owners`
    /// entries by id or handle) and has not left the org since approving
    /// (`security_events`) (flow audit 0.14.0 L9). Wire it with
    /// authentication on.
    pub fn with_approver_standing(
        mut self,
        rbac: Arc<dyn scarab_identity::RbacStore>,
        owners: Vec<String>,
        security_events: Arc<dyn scarab_identity::OrgSecurityEventLog>,
    ) -> Self {
        self.approver_standing = Some(ApproverStandingStores {
            rbac,
            owners,
            security_events,
        });
        self
    }

    /// Compare recorded approver sets as Principal ids at every launch
    /// (ADR-0080 §3).
    pub fn with_identities(mut self, identities: Arc<dyn scarab_identity::IdentityStore>) -> Self {
        self.identities = Some(identities);
        self
    }

    /// Read the members of the groups an Environment's approvers name from
    /// `groups`, and from `log` that one has left the org since they were
    /// added. Without it nobody's approval counts through a group.
    pub fn with_member_groups(
        mut self,
        groups: Arc<dyn scarab_identity::MemberGroupStore>,
        log: Arc<dyn scarab_identity::OrgSecurityEventLog>,
    ) -> Self {
        self.member_groups = Some((groups, log));
        self
    }

    /// Count approvals given through a forge team by `teams`' copies of who
    /// is in it. No launch and no release asks the forge. Without it nobody's
    /// approval counts through a team.
    pub fn with_forge_teams(
        mut self,
        teams: Arc<crate::base::approvers::forge_teams::ForgeTeams>,
    ) -> Self {
        self.forge_teams = Some(teams);
        self
    }

    /// Who an Environment's approvers are.
    fn approvers(&self) -> crate::base::approvers::Approvers<'_> {
        let groups = self.member_groups.as_ref();
        crate::base::approvers::Approvers {
            identities: self.identities.as_deref(),
            groups: groups.map(|(groups, _)| groups.as_ref()),
            log: groups.map(|(_, log)| log.as_ref()),
            teams: self.forge_teams.as_deref(),
        }
    }

    /// What recorded approvals are judged by.
    fn recorded_approvals(&self) -> RecordedApprovals<'_> {
        RecordedApprovals {
            approvers: self.approvers(),
            standing: self.approver_standing.as_ref(),
        }
    }

    /// Consult the `step.admit` Policies at every launch of a Step, in a Run
    /// an Environment governs or not, and record each launch's decision.
    pub fn with_policies(mut self, policies: Arc<dyn scarab_policy::store::PolicyStore>) -> Self {
        self.policies = Some(policies);
        self
    }

    /// Measure an approval's age at launch on `clock` (the server's own
    /// clock; a system clock by default).
    pub fn with_clock(mut self, clock: Arc<dyn scarab_engine::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Refuse, at every launch, a step whose `origin` uses a library version
    /// yanked in the run's org (ADR-0076 §6).
    pub fn with_libraries(
        mut self,
        libraries: Arc<dyn scarab_policy::library::LibraryStore>,
    ) -> Self {
        self.libraries = Some(libraries);
        self
    }

    /// Renew the tokens of `names`, the cloud identities `step`'s unit holds
    /// a token for: the launch's checks again, as things stand now (a yank,
    /// the Environment's launch-time re-check and the `step.admit` Policies,
    /// nothing recorded), then each identity decided again and a token
    /// signed for each admitted one, then the layer below records and writes
    /// them. Each withheld one, and every one when the Step is no longer
    /// admitted (with the refusal's reason), is recorded as stopped in
    /// `unit`'s value ledger, then goes on the Step's withheld list. The stop is in the ledger before anyone
    /// is told, so no replica, and no restart, renews it again for the
    /// Attempt; a crash between the two loses the withheld entry, which is
    /// best effort anyway, never the stop.
    async fn refresh_held(
        &self,
        step: &StepRun,
        unit: &scarab_engine::LogStreamId,
        spec: &StepSpec,
        held: &[crate::logs::HeldIdentity],
    ) -> Result<IdentityRefresh, ExecError> {
        let now = self.clock.now().await;
        let mut withheld = Vec::new();
        let admitted = match self.admit_now(step).await {
            Ok(admission) => {
                // A library's identity the org took back or changed is not
                // renewed (ADR 0099 §7), required or not.
                let lost = library_identity::taken_back(
                    self.libraries.as_deref(),
                    self.db.as_ref(),
                    step,
                    &spec.library,
                )
                .await?;
                withheld.extend(lost.iter().map(|l| library_identity::withheld(l)));
                let lost = library_identity::names_lost(&spec.library, &lost);
                let held: Vec<crate::logs::HeldIdentity> = held
                    .iter()
                    .filter(|h| !lost.contains(&h.identity.name))
                    .cloned()
                    .collect();
                let ctx = self
                    .db
                    .run_deploy_context(&step.run)
                    .await
                    .map_err(|e| ExecError::Other(e.to_string()))?;
                let occasion = Occasion::Refresh {
                    held: &held,
                    targets: &spec.identity_targets,
                };
                let decisions = crate::exec::cloud_identity::decide_cloud_identities(
                    self.cloud_identities.as_ref(),
                    self.db.as_ref(),
                    self.libraries.as_deref(),
                    step,
                    &spec.library,
                    &occasion,
                    ctx.as_ref(),
                    admission.before_approval,
                    admission.environment.as_ref(),
                )
                .await?;
                let admitted = crate::exec::cloud_identity::admit_credentials(
                    self.cloud_identities.as_ref(),
                    decisions,
                    now.0 / 1000,
                    &occasion,
                    &mut withheld,
                )
                .await;
                match admitted {
                    Ok(admitted) => admitted,
                    Err(NotAdmitted::Exchange(failure)) => {
                        return Ok(IdentityRefresh::Failed {
                            error: failure.to_string(),
                            reason: Some(failure.to_string()),
                            expires_at: held.iter().map(|h| h.identity.expires_at).min(),
                        })
                    }
                    Err(NotAdmitted::Exec(e)) => return Err(e),
                }
            }
            Err(ExecError::Refused(why)) => {
                withheld.extend(
                    held.iter()
                        .map(|h| crate::exec::cloud_identity::no_longer_admitted(h, &why)),
                );
                Vec::new()
            }
            Err(e) => return Err(e),
        };
        let stopped: Vec<scarab_engine::MountedIdentity> = held
            .iter()
            .map(|h| &h.identity)
            .filter(|h| !admitted.iter().any(|a| a.name == h.name))
            .cloned()
            .collect();
        self.logs
            .record_identity_stops(unit, &stopped, now)
            .await
            .map_err(|e| {
                ExecError::Other(format!(
                    "recording the cloud identities this refresh stops failed: {e}"
                ))
            })?;
        withheld::record(Some(self.db.as_ref()), step, withheld, now).await;
        // Down to the backend even with none admitted: it empties the key
        // of each stopped identity, and answers Stopped.
        let spec = StepSpec {
            admitted_identities: admitted,
            ..spec.clone()
        };
        self.inner.refresh_identity_tokens(step, &spec).await
    }

    /// Launch `step` with the launch copy `spec`, whose credentials are all
    /// decided: the forge layer above put its own there. What it gives the
    /// Step is on the Run's event log first.
    async fn launch_recorded(
        &self,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<ExecHandle, ExecError> {
        let now = self.clock.now().await;
        let given = self.given.record(self.db.as_ref(), step, spec, now).await?;
        let handle = self.inner.launch(step, spec).await?;
        self.given.launched(step, given.as_ref());
        Ok(handle)
    }

    /// The launch's checks of `step` as things stand now, for a refresh: a
    /// yanked library version and the Environment's re-check refuse, and
    /// the `step.admit` decision is made again and not recorded.
    async fn admit_now(&self, step: &StepRun) -> Result<StepAdmission, ExecError> {
        self.ensure_not_yanked(step).await?;
        let Some(governance) = &self.governance else {
            return Ok(StepAdmission::default());
        };
        ensure_deploy_still_admitted(
            self.db.as_ref(),
            governance.as_ref(),
            self.policies.as_deref(),
            self.recorded_approvals(),
            step,
            None,
            self.clock.now().await.0,
            AdmitDecision::Now,
        )
        .await
    }

    /// Refuse the launch when the step was inlined from a yanked library
    /// version. Every launch is checked, so a Rerun or Retry of a Run created
    /// before the yank is refused as well. This is where `step.admit`
    /// (ADR-0075 §3) will decide; the check is a PolicyInvariant there.
    async fn ensure_not_yanked(&self, step: &StepRun) -> Result<(), ExecError> {
        match crate::govern::libraries::stored_step_yank_refusal(
            self.db.as_ref(),
            self.libraries.as_deref(),
            &step.run,
            &step.step.0,
        )
        .await
        {
            Ok(None) => Ok(()),
            Ok(Some(refusal)) => Err(ExecError::Refused(refusal)),
            Err(e) => Err(ExecError::Other(e)),
        }
    }

    /// Re-check, at every launch of a deploy-context step, that the run's
    /// Environment still exists and still admits its Project (ADR-0071 §2).
    pub fn with_environment_governance(
        mut self,
        governance: Arc<dyn scarab_project::EnvironmentGovernanceStore>,
    ) -> Self {
        self.governance = Some(governance);
        self
    }

    /// Refuse the launch when the run is a deploy whose Environment is gone or
    /// no longer admits its Project. A refusal is [`ExecError::Refused`]: the
    /// scheduler fails the step (`Config`, with this reason) and nothing —
    /// credential, privilege grant, Pod — is used.
    ///
    /// `spec` is the Step's launch spec, whose admitted privileges are
    /// checked against the Project's grant now; a gate has none. `consult`
    /// decides whether the `step.admit` Policies are consulted and the
    /// decision recorded: at a Step's launch, not when a gate passes.
    async fn ensure_still_admitted(
        &self,
        step: &StepRun,
        spec: Option<&StepSpec>,
        consult: bool,
    ) -> Result<StepAdmission, ExecError> {
        match &self.governance {
            Some(governance) => {
                let now = self.clock.now().await.0;
                let policies = self.policies.as_deref().filter(|_| consult);
                ensure_deploy_still_admitted(
                    self.db.as_ref(),
                    governance.as_ref(),
                    policies,
                    self.recorded_approvals(),
                    step,
                    spec,
                    now,
                    AdmitDecision::Attempt,
                )
                .await
            }
            None => Ok(StepAdmission::default()),
        }
    }

    /// Refuse the release of an Environment approval gate whose current
    /// wait recorded its approvals meeting the rules, when the Environment's
    /// rules changed since in a way a launch behind the gate would refuse
    /// ([`release_recheck`](scarab_policy::environment_rules::release_recheck)),
    /// with that launch's reason, or lengthened the wait timer. A gate with
    /// no such record, or a Run no Environment governs, passes as before.
    async fn ensure_approval_still_holds(&self, gate: &StepRun) -> Result<(), ExecError> {
        let Some(governance) = &self.governance else {
            return Ok(());
        };
        let other = |e: &dyn std::fmt::Display| ExecError::Other(e.to_string());
        let Some(ctx) = self
            .db
            .run_deploy_context(&gate.run)
            .await
            .map_err(|e| other(&e))?
        else {
            return Ok(());
        };
        let events = self.db.events(&gate.run).await.map_err(|e| other(&e))?;
        let Some(met) = scarab_engine::environment_approval_met(&events, &gate.step) else {
            return Ok(());
        };
        // The wait timer counts from when the gate's open wait began.
        let wait_began_ms = gate
            .attempts
            .last()
            .filter(|a| a.outcome == scarab_engine::AttemptOutcome::Running)
            .map(|a| a.started_at.0);
        // Gone or no longer admitting the Project: refused by
        // `ensure_still_admitted` before this.
        let Some(g) = governance
            .deploy_governance(&ctx.org, &ctx.project, &ctx.environment)
            .await
            .map_err(|e| ExecError::Other(format!("environment governance store: {e}")))?
        else {
            return Ok(());
        };
        // Approver lists compare as ids, whichever form each was stored in
        // (ADR-0080 §3), as at a launch.
        let identities = self.identities.as_deref();
        let met = (
            crate::base::people::canonical_approver_set(identities, &met.approvers).await,
            met.required,
        );
        let (counted, uncounted) = self
            .recorded_approvals()
            .counted(&events, &gate.step, &ctx)
            .await
            .map_err(ExecError::Other)?;
        let protection = self
            .approvers()
            .rules(&ctx.org, &g.effective_protection(), &counted)
            .await
            .map_err(|e| ExecError::Other(format!("the approver groups: {e}")))?;
        let protection = if protection.refuses_self_approval() {
            let db = self.db.as_ref();
            let asked = asked_at_gate(db, identities, &gate.run, &events, &gate.step);
            protection.asked_by(asked.await.map_err(|e| other(&e))?)
        } else {
            protection
        };
        let refusal = scarab_policy::environment_rules::release_recheck(
            scarab_policy::environment_rules::ReleaseFacts {
                environment: &ctx.environment,
                git_ref: &ctx.git_ref,
                protection: &protection,
                gate: &gate.step.0,
                met: &met,
                wait_began_ms,
                counted: &counted,
                uncounted: &uncounted,
                now_ms: self.clock.now().await.0,
            },
        );
        if let Some(r) = refusal {
            return Err(ExecError::Refused(r));
        }
        self.ensure_gate_resolve_allows(gate, &ctx, &events).await
    }

    /// Refuse a timer release that a `gate.resolve` Policy denies now
    /// (flow audit 0.14.0 L9): one added, or one whose rule reads the time,
    /// since the approvals were decided. The decision is recorded like an
    /// approval's.
    async fn ensure_gate_resolve_allows(
        &self,
        gate: &StepRun,
        ctx: &scarab_engine::DeployContext,
        events: &[scarab_engine::EventKind],
    ) -> Result<(), ExecError> {
        let Some(policies) = self.policies.as_deref() else {
            return Ok(());
        };
        let other = |e: &dyn std::fmt::Display| ExecError::Other(e.to_string());
        let Some(facts) = crate::govern::policy_checkpoints::GateResolveFacts::load(
            self.db.as_ref(),
            self.identities.as_deref(),
            Some(policies),
            &gate.run,
            &gate.step,
            Some(ctx),
            true,
        )
        .await
        .map_err(|e| other(&e))?
        else {
            return Ok(());
        };
        // As at an approval: ids compared, handles for the Policy to read.
        let identities = self.identities.as_deref();
        let ids = crate::base::people::canonical_ids(
            identities,
            &scarab_engine::gate_approvers(events, &gate.step),
        )
        .await;
        let people =
            crate::base::people::People::lookup(identities, ids.iter().map(String::as_str)).await;
        let approvals: Vec<crate::govern::policy_checkpoints::Named> = ids
            .iter()
            .map(|id| crate::govern::policy_checkpoints::Named {
                id: id.clone(),
                handle: people.handle(id),
            })
            .collect();
        let now = self.clock.now().await.0;
        let Some(decision) = facts
            .decide_timer_release(&approvals, now)
            .await
            .map_err(|e| other(&e))?
        else {
            return Ok(());
        };
        let denied = decision.is_denied().then(|| decision.attributed_messages());
        facts
            .record(Some(policies), decision, now)
            .await
            .map_err(|e| other(&e))?;
        match denied {
            Some(messages) => Err(ExecError::Refused(messages.join("; "))),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl Executor for SecretInjectingExecutor {
    async fn workspace_provisioning(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, ExecError> {
        // Forward — same forward-or-drop hazard as `artifacts` (98ea804) and
        // `output_identity` (56220d7). This method is REQUIRED on the trait
        // precisely so this line cannot be forgotten by a future decorator.
        self.inner.workspace_provisioning(handle).await
    }

    async fn launch(&self, step: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        // ADR-0076 §6: a yanked library version never launches, whatever
        // the run's age. Before any credential is used.
        self.ensure_not_yanked(step).await?;
        // ADR-0071 §2 at the point of use: every launch of a deploy-context
        // step is re-admitted, not only one that signs an identity or
        // resolves a secret. A step with neither can still carry admitted privileges
        // (`privileged`, capabilities, a raw k8s overlay) frozen into its spec
        // at Run creation; gating only credential use let a revoked Project's
        // privileged rerun launch indefinitely. A run with no deploy context
        // (ordinary CI) returns early inside the check.
        let admission = self.ensure_still_admitted(step, Some(spec), true).await?;
        // The Run's deploy context, read once for the cache scope, the cloud
        // identities and the secrets below.
        let ctx = self
            .db
            .run_deploy_context(&step.run)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        // What this launch gives the Step less of than its Pipeline
        // declares: recorded and logged before the Step launches.
        let mut withheld = Vec::new();
        let mut base = None;
        // The Environment's cache scope (git-bug 31a2533): a Step uses
        // `env:<name>` only when the Environment admits it now, an approved
        // Environment approval gate upstream admitting it, the rule its
        // cloud identities follow. Any other Step keeps its ref's scope. The scheduler
        // resolved both; the Environment's is dropped unless it applies.
        if spec.cache.as_ref().is_some_and(|c| c.approved.is_some()) {
            let governed = ctx.as_ref().is_some_and(|ctx| !ctx.locked_out);
            let s = base.get_or_insert_with(|| spec.clone());
            if let Some(cache) = s.cache.as_mut() {
                if governed && !admission.before_approval {
                    cache.use_approved_scope();
                } else {
                    cache.approved = None;
                    tracing::info!(
                        run = %step.run.0,
                        step = %step.step.0,
                        "the Environment's cache scope is not used; the ref's is"
                    );
                }
            }
        }
        // A library Step's identity whose choice the org took back or changed
        // since the Run was created (ADR 0099 §7): a required one refuses the
        // launch, before an identity's credential is made, and an optional one is not
        // asked for.
        let lost = library_identity::taken_back(
            self.libraries.as_deref(),
            self.db.as_ref(),
            step,
            &spec.library,
        )
        .await?;
        if let Some(required) = lost.iter().find(|l| !l.optional) {
            return Err(ExecError::Refused(library_identity::refusal(required)));
        }
        withheld.extend(lost.iter().map(|l| library_identity::withheld(l)));
        let lost_names = library_identity::names_lost(&spec.library, &lost);
        let names: Vec<String> = spec
            .identities
            .iter()
            .filter(|n| !lost_names.contains(*n))
            .cloned()
            .collect();
        for w in &spec.library.withheld {
            withheld::warn(step, w);
        }
        // The cloud identities the Step asks for (ADR-0090), resolved and
        // admitted again at this launch: each admitted one rides the launch
        // copy with the token signed for it, which the ledger layer records
        // and the backend writes; each withheld one is on the Step's
        // withheld list.
        // The Step's secrets, stored and typed for the Run: an `env: true` one
        // sets a variable an identity may not.
        let typed = self.open_secret_inputs(step, spec).await?;
        let declared: Vec<_> = spec.secrets.iter().cloned().chain(typed.refs()).collect();
        let occasion = Occasion::Launch {
            names: &names,
            targets: &spec.identity_targets,
            step_env: &spec.env,
            secrets: &declared,
        };
        let decisions = crate::exec::cloud_identity::decide_cloud_identities(
            self.cloud_identities.as_ref(),
            self.db.as_ref(),
            self.libraries.as_deref(),
            step,
            &spec.library,
            &occasion,
            ctx.as_ref(),
            admission.before_approval,
            admission.environment.as_ref(),
        )
        .await?;
        let admitted = crate::exec::cloud_identity::admit_credentials(
            self.cloud_identities.as_ref(),
            decisions,
            self.clock.now().await.0 / 1000,
            &occasion,
            &mut withheld,
        )
        .await;
        let admitted = match admitted {
            Ok(admitted) => admitted,
            Err(NotAdmitted::Exchange(failure)) => return Err(ExecError::Held(failure.hold())),
            Err(NotAdmitted::Exec(e)) => return Err(e),
        };
        if !admitted.is_empty() {
            let s = base.get_or_insert_with(|| spec.clone());
            // A credential server in the Pod when the Step reads an
            // identity through it, with a token drawn for this launch.
            s.credential_server_token = admitted
                .iter()
                .any(|a| a.served())
                .then(crate::exec::cloud_identity::credential_server_token);
            s.admitted_identities = admitted;
        }
        // The variable of a library's entry says that the Step has its
        // identity, so it goes with one this launch gives no credential for.
        if !spec.library.identities.is_empty() {
            let s = base.get_or_insert_with(|| spec.clone());
            let admitted: std::collections::BTreeSet<&str> = s
                .admitted_identities
                .iter()
                .map(|a| a.name.as_str())
                .collect();
            library_identity::drop_env(&mut s.env, &spec.library, &lost, &admitted);
        }
        let spec = base.as_ref().unwrap_or(spec);
        // A Step of a Run locked out of its Environment (fork code) gets
        // none of the secrets it declares, nor does one of a Run that names
        // no Environment: Run creation refuses such a Step (flow audit S2),
        // so only a Run created before that refusal (in flight across the
        // upgrade, or retried or rerun after it) still launches one, as it
        // did. The Run page derives the same from the stored Run
        // (`secrets_withheld` and the Step's `withheld`); the log says it
        // where an operator reads launches (git-bug b60d54e), once per Step.
        if let Some(w) = withheld::stored_secrets(spec, ctx.as_ref()) {
            withheld::warn(step, &w);
        }
        // No declared secrets, or no deploy context to resolve them in:
        // nothing further to inject.
        let Some(ctx) = ctx.filter(|_| !spec.secrets.is_empty()) else {
            withheld::record(
                Some(self.db.as_ref()),
                step,
                withheld,
                self.clock.now().await,
            )
            .await;
            if typed.is_empty() {
                return self.launch_recorded(step, spec).await;
            }
            let mut spec = spec.clone();
            typed.mount(&mut spec);
            return self.launch_recorded(step, &spec).await;
        };
        // One Project within one Environment (ADR-0071 §6) — the Project's
        // name is its repo's forge name (1:1 in v1, ADR-0046).
        let environment = ctx.environment.clone();
        let scope = SecretScope::EnvironmentProject {
            org: ctx.org,
            project: ctx.project,
            environment: ctx.environment,
        };
        // Resolve (with inheritance), register each value with the redactor, and
        // honor the fork-PR lockout — all inside `resolve_step_secrets`.
        let keys: Vec<String> = spec.secrets.iter().map(|s| s.name.clone()).collect();
        let optional = &spec.library.optional_secrets;
        let (resolved, unset) = match resolve_each(
            self.secrets.as_ref(),
            &scope,
            &keys,
            optional,
            ctx.locked_out,
        )
        .await
        {
            Ok(resolved) => resolved,
            // A secret set in no scope the Step reads holds the launch back:
            // the scheduler tries it again a few times, then fails the Step,
            // which says which secret is missing.
            Err((key, e)) => {
                let unset = matches!(e, scarab_secrets::SecretError::NotFound)
                    .then(|| withheld::secret_not_set(&key, &environment));
                withheld.extend(unset.clone());
                withheld::record(
                    Some(self.db.as_ref()),
                    step,
                    withheld,
                    self.clock.now().await,
                )
                .await;
                return Err(match unset {
                    Some(w) => ExecError::Held(LaunchHold {
                        condition: InfraCondition::new("SecretNotSet", Some(w.reason)),
                        refused: true,
                    }),
                    None => ExecError::Other(e.to_string()),
                });
            }
        };
        withheld.extend(
            unset
                .iter()
                .map(|key| withheld::optional_secret_not_set(key, &environment)),
        );
        withheld::record(
            Some(self.db.as_ref()),
            step,
            withheld,
            self.clock.now().await,
        )
        .await;

        // The values ride the launch copy only. The executor mounts each one
        // as a file and never writes a value into the Pod spec (ADR-0014).
        let mut spec = spec.clone();
        spec.secrets.retain(|s| !unset.contains(&s.name));
        spec.resolved_secrets = scarab_engine::ResolvedSecrets(resolved);
        if let Some(name) = spec.resolved_secrets.first_non_text_env(&spec.secrets) {
            return Err(ExecError::Refused(format!(
                "secret `{name}` is not UTF-8 text, so it cannot be an environment variable: \
                 remove `env: true` and read the file $SCARAB_SECRETS/{name}"
            )));
        }
        typed.mount(&mut spec);
        self.launch_recorded(step, &spec).await
    }

    async fn has_started(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        self.inner.has_started(handle).await
    }

    async fn poll(&self, handle: &ExecHandle) -> Result<ExecState, ExecError> {
        // Redact the failure cause on the way through. This decorator is the
        // only layer that holds BOTH the executor's diagnosis and the redactor:
        // the cause is minted in the backend adapter (which has no secrets) and
        // consumed by the scheduler (which has no redactor), so this is the one
        // seam where the scrub can happen at all. Without it the k8s messages
        // now carried in `cause` (ADR-0068) would reach `attempts.failure_detail`
        // and the API verbatim — the log pipeline's scrub does not cover them.
        Ok(match self.inner.poll(handle).await? {
            ExecState::Failed {
                exit_code,
                class,
                cause: Some(cause),
            } => ExecState::Failed {
                exit_code,
                class,
                cause: Some(self.logs.redact_text_for_handle(&handle.0, &cause).await),
            },
            other => other,
        })
    }

    async fn gate_refusal(
        &self,
        gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, ExecError> {
        // ADR-0076 §6: a gate inlined from a yanked library version does not
        // pass, as a step from one does not launch. ADR-0071 §2: a gate in a
        // deploy Run does not pass once its Environment is gone or no longer
        // admits the Project — the check the API's release and approve routes
        // make (git-bug 492a603). An Environment approval gate whose
        // approvals met the rules passes only while they still hold: the
        // ref and the approver set (flow audit 0.14.0 L9). Then whatever the
        // wrapped executor says.
        let refused = match self.ensure_not_yanked(gate).await {
            Ok(()) => match self.ensure_still_admitted(gate, None, false).await {
                Ok(_) => self.ensure_approval_still_holds(gate).await,
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        };
        match refused {
            Ok(()) => self.inner.gate_refusal(gate).await,
            Err(ExecError::Refused(refusal)) => Ok(Some(refusal)),
            Err(e) => Err(e),
        }
    }

    async fn plugin_wait_refusal(
        &self,
        gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, ExecError> {
        if let Some(plugins) = self.plugins.as_deref() {
            let refusal = crate::plugin::store::unbound_choice(self.db.as_ref(), plugins, gate)
                .await
                .map_err(ExecError::Other)?;
            if refusal.is_some() {
                return Ok(refusal);
            }
        }
        self.inner.plugin_wait_refusal(gate).await
    }

    async fn check_condition(
        &self,
        gate: &scarab_engine::StepRun,
        condition: &scarab_engine::GateCondition,
    ) -> Result<scarab_engine::ConditionCheck, ExecError> {
        // ADR-0091 §2: an approval by condition passes the `gate.resolve`
        // Policies as a person's approval does, with no actor. The decision
        // goes back to the scheduler, which records it with the reach it
        // decides, in one transaction: recorded here, a reach that a crash
        // or an intervention cut short would leave a decision for a gate
        // that never moved, and the next pass would record another. Then
        // whatever the wrapped executor says.
        if let Some(policies) = self.policies.as_deref() {
            let other = |e: &dyn std::fmt::Display| ExecError::Other(e.to_string());
            let ctx = self
                .db
                .run_deploy_context(&gate.run)
                .await
                .map_err(|e| other(&e))?;
            let facts = crate::govern::policy_checkpoints::GateResolveFacts::load(
                self.db.as_ref(),
                self.identities.as_deref(),
                Some(policies),
                &gate.run,
                &gate.step,
                ctx.as_ref(),
                false,
            )
            .await
            .map_err(|e| other(&e))?;
            if let Some(facts) = facts.filter(|f| f.has_policies()) {
                let now = self.clock.now().await.0;
                let decision = facts
                    .decide_condition(condition, now)
                    .await
                    .map_err(|e| other(&e))?;
                let refusal = decision
                    .is_denied()
                    .then(|| decision.attributed_messages().join("; "));
                let record = serde_json::to_value(facts.decision_record(decision, now))
                    .map_err(|e| other(&e))?;
                let check = match refusal {
                    Some(r) => scarab_engine::ConditionCheck {
                        refusal: Some(r),
                        decision: None,
                    },
                    None => self.inner.check_condition(gate, condition).await?,
                };
                return Ok(scarab_engine::ConditionCheck {
                    decision: Some(record),
                    ..check
                });
            }
        }
        self.inner.check_condition(gate, condition).await
    }

    async fn infra_condition(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::InfraCondition>, ExecError> {
        // Forward and scrub, for the same reason as `poll` above: an infra
        // condition quotes the backend verbatim and is appended to the run's
        // event log, which has no redactor of its own.
        let Some(c) = self.inner.infra_condition(handle).await? else {
            return Ok(None);
        };
        let message = match c.message.as_deref() {
            Some(m) => Some(self.logs.redact_text_for_handle(&handle.0, m).await),
            None => None,
        };
        Ok(Some(scarab_engine::InfraCondition { message, ..c }))
    }

    async fn delete_unit_secrets(&self, handle: &ExecHandle) -> Result<(), ExecError> {
        // Forward: a no-op would leave every credential of the wrapped
        // executor stored.
        self.inner.delete_unit_secrets(handle).await
    }

    async fn refresh_identity_tokens(
        &self,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<IdentityRefresh, ExecError> {
        // The identities the unit holds a token for, from its value ledger:
        // durable, so a refresh on another replica or after a restart
        // renews the same ones. One a refresh withheld is recorded there as
        // stopped, and is not renewed again; when every one is stopped
        // nothing is held, and the refresher stops for the Attempt.
        let Some(unit) = crate::logs::step_unit(step) else {
            return Ok(IdentityRefresh::Stopped);
        };
        let held = self
            .logs
            .held_identity_tokens(&unit)
            .await
            .map_err(|e| ExecError::Other(format!("reading the unit's value ledger: {e}")))?;
        if held.is_empty() {
            return Ok(IdentityRefresh::Stopped);
        }
        let expires_at = held.iter().map(|h| h.identity.expires_at).min();
        match self.refresh_held(step, &unit, spec, &held).await {
            Ok(refresh) => Ok(refresh),
            Err(e) => Ok(IdentityRefresh::Failed {
                error: e.to_string(),
                reason: None,
                expires_at,
            }),
        }
    }

    async fn log_source_state(
        &self,
        src: &scarab_engine::LogSourceRef,
    ) -> Result<scarab_engine::LogSourceState, ExecError> {
        self.inner.log_source_state(src).await
    }

    async fn cancel(&self, handle: &ExecHandle) -> Result<(), ExecError> {
        self.inner.cancel(handle).await
    }

    fn unit_handle(
        &self,
        step: &scarab_engine::StepRun,
    ) -> Option<scarab_engine::ports::ExecHandle> {
        self.inner.unit_handle(step)
    }

    async fn torn_down(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        self.inner.torn_down(handle).await
    }

    async fn output(&self, handle: &ExecHandle) -> Result<Option<String>, ExecError> {
        self.inner.output(handle).await
    }

    async fn output_identity(&self, handle: &ExecHandle) -> Result<Option<String>, ExecError> {
        // Forward the content identity (ADR-0061 s8) — this was MISSING until
        // ADR-0064 s2: the trait default returned `None`, so a secrets-wired
        // deployment (every real one) recorded no identity, restart compared
        // roots, and skip-if-unchanged could never fire (the 945b1f4 failure
        // shape, reintroduced by this wrapper). Same forward-or-drop hazard
        // as `results`/`artifacts` below.
        self.inner.output_identity(handle).await
    }

    async fn results(
        &self,
        handle: &ExecHandle,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, ExecError> {
        // Forward to the wrapped executor — this decorator only augments `launch`;
        // named-results capture (ADR-0041) must pass straight through, or a
        // secrets-wired deployment would silently drop every step's results.
        self.inner.results(handle).await
    }

    async fn results_skipped(
        &self,
        handle: &ExecHandle,
    ) -> Result<scarab_engine::SkippedResults, ExecError> {
        // Forward: the default would hide the wrapped executor's list.
        self.inner.results_skipped(handle).await
    }

    fn collects_artifacts(&self) -> bool {
        self.inner.collects_artifacts()
    }

    async fn made_for_process_sandbox(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        self.inner.made_for_process_sandbox(handle).await
    }

    async fn results_delivery_failure(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<String>, ExecError> {
        // REQUIRED evidence method: forward, or a k8s results-sidecar failure
        // behind this decorator reads as the author's missing result (0cb5895).
        self.inner.results_delivery_failure(handle).await
    }

    async fn artifacts(
        &self,
        handle: &ExecHandle,
    ) -> Result<Vec<scarab_engine::ArtifactMeta>, ExecError> {
        // Forward the harvested artifact index (ADR-0052) — same forward-or-drop
        // hazard as `results` above, and the one that actually bit: the trait
        // default returns EMPTY, so a secrets-wired deployment (i.e. every real
        // one) made the scheduler see "this step published nothing" for every
        // step. The blobs were uploaded and the Pod annotation written, but
        // `put_artifacts` was never called and `GET /v1/runs/{id}/artifacts`
        // returned `[]` forever (98ea804).
        self.inner.artifacts(handle).await
    }

    async fn cache_saves(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::CacheSaves>, ExecError> {
        // Same forward-or-drop hazard as `artifacts` (ADR-0065 s1): the trait
        // default answers `None`, which would silently drop every cache save
        // of the wrapped executor.
        self.inner.cache_saves(handle).await
    }

    async fn log_stream(
        &self,
        step: &StepRun,
        from: scarab_engine::LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        // Forward the log tail unchanged (ADR-0013); redaction happens downstream
        // in the pipeline, not here.
        self.inner.log_stream(step, from).await
    }

    async fn sidecar_log_stream(
        &self,
        step: &StepRun,
        container: &str,
        from: scarab_engine::LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        // Same forward-unchanged treatment as `log_stream` (ADR-0058 sidecar tail).
        self.inner.sidecar_log_stream(step, container, from).await
    }

    // ADR-0058 shared-service methods forward to the wrapped executor. Without
    // these, the trait's DEFAULT impls shadow the k8s executor's real ones — and
    // the default `launch_service` REJECTS, so any secrets-wired deployment would
    // refuse every shared service even on the k8s backend. Same forward-or-drop
    // hazard as `results`/`log_stream` above.
    async fn launch_service(
        &self,
        run: &scarab_engine::RunId,
        take: i64,
        name: &str,
        spec: &scarab_pipeline::ServiceSpec,
        org: Option<&str>,
    ) -> Result<ExecHandle, ExecError> {
        self.inner.launch_service(run, take, name, spec, org).await
    }

    async fn service_ready(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        self.inner.service_ready(handle).await
    }

    fn service_unit_handle(
        &self,
        run: &scarab_engine::RunId,
        take: i64,
        name: &str,
    ) -> Option<ExecHandle> {
        self.inner.service_unit_handle(run, take, name)
    }

    async fn teardown_service(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        self.inner.teardown_service(handle).await
    }

    async fn service_log_stream(
        &self,
        handle: &ExecHandle,
        from: scarab_engine::LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        self.inner.service_log_stream(handle, from).await
    }
}

/// Resolve a step's scoped secrets and prepare them for injection (ADR-0014,
/// 0013): fetch each `key` at `scope` from `provider` and return the values
/// as `(key, value)` pairs, the value bytes as stored. The executor writes
/// each one as a file under `/scarab/secrets/`. The value ledger records
/// them from the launch spec before the executor writes them, so the log
/// pipeline redacts them (git-bug 2d78464).
pub async fn resolve_step_secrets(
    provider: &dyn scarab_secrets::SecretProvider,
    scope: &scarab_secrets::SecretScope,
    keys: &[String],
    locked_out: bool,
) -> Result<Vec<(String, Vec<u8>)>, scarab_secrets::SecretError> {
    resolve_each(provider, scope, keys, &[], locked_out)
        .await
        .map(|(values, _)| values)
        .map_err(|(_, e)| e)
}

/// The values of a Step's secrets, and the names that are set in no scope.
type ResolvedSecrets = (Vec<(String, Vec<u8>)>, Vec<String>);

/// [`resolve_step_secrets`], its error naming the key it failed on. One of
/// `optional` that is set in no scope is no error: its name is returned beside
/// the values.
async fn resolve_each(
    provider: &dyn scarab_secrets::SecretProvider,
    scope: &scarab_secrets::SecretScope,
    keys: &[String],
    optional: &[String],
    locked_out: bool,
) -> Result<ResolvedSecrets, (String, scarab_secrets::SecretError)> {
    // Fork-PR lockout (ADR-0015): untrusted runs get NO secrets, so we never
    // even read them from the provider.
    if locked_out {
        return Ok(Default::default());
    }
    let mut env = Vec::with_capacity(keys.len());
    let mut unset = Vec::new();
    for key in keys {
        // `resolve` (not `get`) so an env-scoped run inherits repo/org secrets
        // (ADR-0037); the exact scope is tried first, so exact hits are unchanged.
        match provider.resolve(scope, key).await {
            Ok(secret) => env.push((key.clone(), secret.value)),
            Err(scarab_secrets::SecretError::NotFound) if optional.contains(key) => {
                unset.push(key.clone())
            }
            Err(e) => return Err((key.clone(), e)),
        }
    }
    Ok((env, unset))
}

#[cfg(test)]
mod tests {
    use scarab_pipeline::{AllowFailure, ExitCodes};
    use scarab_policy::schema::Capped;

    /// A Policy sees `any` as 1 to 125, and a list as its own codes, which
    /// may name 126 and 127.
    #[test]
    fn a_policy_reads_any_as_1_to_125() {
        let any = super::admitted_allow_failure(&AllowFailure {
            exit_codes: ExitCodes::Any,
            when: None,
        });
        assert!(any.any);
        assert_eq!(any.exit_codes, Capped::new((1..=125).collect()).unwrap());
        let listed = super::admitted_allow_failure(&AllowFailure {
            exit_codes: ExitCodes::Codes(vec![127, 2]),
            when: None,
        });
        assert!(!listed.any);
        assert_eq!(listed.exit_codes, Capped::new(vec![2, 127]).unwrap());
    }
}
