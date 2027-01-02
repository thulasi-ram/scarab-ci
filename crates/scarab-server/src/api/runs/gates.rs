//! Gates: a person approving or rejecting one, and an outside system
//! releasing one with a gate token.

use axum::body::Bytes;
use axum::extract::FromRef;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use scarab_engine::{
    AttemptId, EventKind, EventPayload, RunId, StepId, StepStatus, Timestamp, EVENT_VERSION,
};
use scarab_identity::Action;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::runs::rerun::rerun_outcome;
use crate::auth::authorize_scoped_caller;
use crate::base::approvers::forge_teams::approver_group_unread;
use crate::base::error::ApiError;
use crate::base::people;
use crate::base::run_facts::run_scope;
use crate::govern::gate_release::{gate_reject_reason, ApprovalRule, GateRelease};
use crate::govern::policy_checkpoints;
use crate::state::AppState;

/// The answer to a gate approval.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateApprovalDto {
    /// The gate has released (now or before this approval).
    pub released: bool,
    /// The approvals recorded on the gate's current wait that count: on an
    /// Environment approval gate, its approvers' only. Absent when the gate
    /// had already released.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approvals: Option<Vec<String>>,
    /// When the gate releases (epoch ms): the approvals are in and the
    /// Environment's wait timer is still running. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub releases_at: Option<i64>,
    /// Why approvals given through a forge team were not counted: the forge
    /// did not say who is in it. The approval is recorded; approving again
    /// asks the forge again. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `POST /v1/runs/{id}/gates/{step}/approve` body: the wait the approval
/// is of.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ApproveGateRequest {
    /// The gate's open wait: the id of its latest Attempt while that
    /// Attempt runs (`attempt_list` on the Run's step). The approval counts
    /// for that wait only; any other wait is a 409.
    pub attempt: String,
}

/// `POST /v1/runs/{id}/gates/{step}/reject` body: the wait being failed,
/// and why.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RejectGateRequest {
    /// The gate's open wait, as for an approval. Any other wait is a 409.
    pub attempt: String,
    /// The human reason, journalled on the gate's verdict and its Attempt.
    /// Required: 1 to 1024 bytes once trimmed.
    pub reason: String,
}

/// Approve a manual gate
///
/// The authenticated principal's
/// approval is recorded on the event log (append-only, idempotent).
///
/// The body names the wait the approval is of (`attempt`). The step must be
/// a waiting `manual` gate (404 no such step, 409 otherwise) and the wait
/// its open one (409 when a Rerun or a retry closed it): both are checked
/// before a step-up is asked, and the approval and the release are fenced
/// on that wait, so a decision about one wait never moves the next.
///
/// An **Environment approval gate** (a Step after it uses the
/// Run's Environment's authority) releases only once the accumulated
/// approvals satisfy the Environment's effective rules for the run's Project
/// (`admits`) and its wait timer has run out on the gate's wait
/// clock. Only its approvers approve it: anyone else is refused (403
/// `not_an_approver`) before a step-up is asked, and so is whoever started or
/// reran the Run where the Environment's `self_approval` is `refuse` (403
/// `self_approval_refused`). The approvals a 202
/// lists are the approvers' only. When its approvers name a forge team, the
/// forge is asked who is in it first, unless it was under a minute ago; while
/// it does not say, nobody's approval counts through the team. Approvals that
/// complete the rules early
/// are kept: the gate is released by the scheduler when the timer runs out.
/// On release the
/// deployment is written to the legacy history. Every other `manual` gate is
/// a plain gate: it releases on the first approval, with no step-up. An API
/// token never approves a gate by itself: its approval of any gate, a plain
/// one included, raises a StepUpConfirmationRequest its owner confirms. If the
/// Environment no longer exists or no longer admits the Project, no gate of
/// the Run releases (409). Authz'd as a write.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/gates/{step}/approve",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "the gate step's key (preferred) or its authored step id, percent-encoded")
    ),
    request_body = ApproveGateRequest,
    responses(
        (status = 202, body = GateApprovalDto, description = "approval recorded: the gate released, or it waits for more approvals or for its wait timer"),
        (status = 400, description = "a body without `attempt`, or with another key"),
        (status = 403, description = "the caller may not approve (insufficient role), is not one of the Environment's approvers on an Environment approval gate (`not_an_approver`, JSON; asked before any step-up, nothing recorded), started or reran the Run where the Environment does not count that (`self_approval_refused`, JSON; the same), a step-up is required (`step_up_required`, JSON), or a `gate.resolve` Policy refused the approval or holds the gate (plain text naming the Policy)"),
        (status = 404, description = "no such run or step"),
        (status = 409, description = "not an approvable gate (not a manual gate, not pending, or not reached yet), `attempt` is not the gate's open wait, or the run's Environment no longer exists or no longer admits its project; or the caller could count only through a forge team whose members the forge did not say just now (`approver_group_unread`, JSON; asked before any step-up, nothing recorded)"),
        (status = 429, description = "the caller had Scarab ask the forge about teams too often; `Retry-After` says when to try again")
    )
)]
pub(crate) async fn approve_gate(
    State(st): State<AppState>,
    Extension(guard): Extension<crate::step_up::GuardCtx>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    body: Bytes,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, scope.as_ref()).await?;
    let principal = caller.principal.clone();
    let step = StepId(step);
    // ADR-0086 §6: a PrincipalToken never approves a `manual` Gate by
    // itself. An issued token (an API token) raises a
    // StepUpConfirmationRequest for every Gate, a plain one included, so its
    // owner confirms each approval. An `oauth` token (an app acting for its
    // owner) is refused with no request raised, so text an outsider wrote
    // into a log cannot send the owner a stream of confirmations. A session
    // decides as before.
    // Nor does a Plugin acting for its caller (ADR-0086 §4): PluginApi does
    // not serve this route, and this refuses a call that reaches it anyway.
    if caller.plugin_installation.is_some() {
        return Err(ApiError::Coded {
            status: StatusCode::FORBIDDEN,
            code: "token_never_approves",
            message: "a plugin acting for its caller never approves a gate".into(),
        });
    }
    let token_approval = match caller.grant.as_ref().map(|t| t.kind) {
        None => false,
        Some(scarab_identity::PrincipalTokenKind::Issued) => true,
        Some(
            scarab_identity::PrincipalTokenKind::Oauth
            | scarab_identity::PrincipalTokenKind::Agent
            | scarab_identity::PrincipalTokenKind::Service,
        ) => {
            return Err(ApiError::Coded {
                status: StatusCode::FORBIDDEN,
                code: "token_never_approves",
                message: "a token of an app, an agent or a service account never approves a \
                          gate; approve it in a browser, or with an API token that you use \
                          yourself, where you confirm the approval"
                    .into(),
            })
        }
    };

    // The step must take an approval, and the body name its open wait,
    // before anything else is asked: a step-up for a step that does not
    // exist, or for a wait a Rerun closed, would confirm nothing.
    let steps = st.db.steps_of_run(&run).await.map_err(ApiError::Db)?;
    let open = rerun_outcome(scarab_engine::approvable_gate_wait(&steps, &step))?;
    let req: ApproveGateRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("bad approve body: {e}")))?;
    let wait = AttemptId(req.attempt);
    // The wait timer counts from when the wait began.
    let Some(wait_began) = open.filter(|a| a.id == wait).map(|a| a.started_at.0) else {
        return Err(stale_wait(&step, &wait));
    };

    // 0. The governing Environment's effective rules for this Project
    //    (ADR-0071 §3), resolved NOW — before the approval is recorded,
    //    because they decide whether recording it needs a step-up (ADR-0073
    //    §3): an approval on a gate of an Environment with approvers is a
    //    crown jewel. So is one whose Environment cannot be resolved (gone,
    //    no longer admitting the Project, or a store error) while governance
    //    is wired — fail-closed: the approval would count if it came back.
    //    A plain gate, or an Environment with no approvers, is exempt. The
    //    same snapshot then governs the release below, so the approval is
    //    judged and released under one set of rules.
    let ctx = st.db.run_deploy_context(&run).await.map_err(ApiError::Db)?;
    // ADR-0078 §1: only an Environment approval gate needs the approvers
    // and a step-up; a plain gate in the same Run releases on the first
    // approval.
    let approval_gate = ctx.is_some() && stored_environment_approval_gate(&st, &run, &step).await?;
    // The approval stays recorded when the gate is held; it counts if the
    // Environment is restored.
    let release = GateRelease::check(
        st.db.as_ref(),
        st.environment_governance.as_deref(),
        st.libraries.as_deref(),
        ctx.as_ref(),
        &run,
        &step,
        "approval recorded, but the gate cannot release",
    )
    .await;
    // With whom each approver stands for now, a member group included. The
    // people of a group cannot be guessed: a store that does not answer
    // refuses the approval, and nothing is recorded. A plain gate asks
    // nobody.
    let mut asked_too_often = None;
    let governance = match release.environment {
        Ok(Some(p)) if approval_gate => {
            let org = ctx.as_ref().map_or("", |c| c.org.as_str());
            let mut judged = vec![principal.subject.clone()];
            if p.approvers
                .iter()
                .any(|a| scarab_identity::names_a_group(a))
            {
                judged.extend(current_gate_approvers(&st, &run, &step).await?);
            }
            let (rules, too_often) = st
                .approvers()
                .rules_for_approval(org, &p, &judged, &principal.subject)
                .await?;
            asked_too_often = too_often;
            Ok(Some(
                st.for_whoever_asked(rules, &run, &step)
                    .await
                    .map_err(ApiError::Db)?,
            ))
        }
        Ok(_) => Ok(None),
        Err(e) => Err(e),
    };
    // Why the gate is held, when its Environment's rules cannot be resolved.
    let (governance, held) = match governance {
        Ok(rules) => (rules, None),
        Err(why) => (None, Some(why)),
    };
    let rule = ApprovalRule::of(approval_gate, held.is_none().then_some(governance.as_ref()));
    // An approval from someone whose approval cannot count is refused with
    // the reason, before a passkey is asked of them, and is not recorded. So
    // is one that could count only through a forge team nobody can check now.
    let mut note = None;
    if let (ApprovalRule::Approvers(p) | ApprovalRule::SomebodyElse(p), Some(c)) = (&rule, &ctx) {
        if p.leaves_out(&principal.subject) {
            return Err(self_approval_refused(
                principal.handle(),
                &c.environment,
                p.nobody_left(),
            ));
        }
        let unread: Vec<&str> = p.unread().collect();
        if !p.counts_approval_of(&principal.subject) {
            return Err(match asked_too_often {
                _ if unread.is_empty() => not_an_approver(principal.handle(), &c.environment),
                Some(e) => e.into(),
                None => approver_group_unread(&unread, &c.environment),
            });
        }
        if !unread.is_empty() {
            note = Some(format!(
                "The approval is recorded. {}. Approvals given through that team were not \
                 counted; approve again to count them.",
                unread.join(". ")
            ));
        }
    }
    match (&rule, &ctx) {
        (ApprovalRule::Approvers(_), Some(c)) => {
            guard
                .require(vec![format!(
                    "approves a deploy of `{}` into `{}`, which requires approvers",
                    c.project, c.environment
                )])
                .await?
        }
        (ApprovalRule::Held, Some(c)) => {
            guard
                .require(vec![format!(
                    "approves a deploy of `{}` into `{}`, whose rules cannot be resolved",
                    c.project, c.environment
                )])
                .await?
        }
        _ if token_approval => {
            guard
                .require(vec![format!(
                    "approves the gate `{}` with an API token; its owner confirms every \
                         approval a token makes",
                    step.0
                )])
                .await?
        }
        _ if !approval_gate => guard.exempt("not an Environment approval gate"),
        _ => guard.exempt("no approvers required"),
    }

    // ADR-0076 §6: a gate inlined from a yanked library version neither
    // takes an approval nor releases.
    release.step?;

    // 1. `gate.resolve` (ADR-0075 §2, ADR-0078 §6): one decision for this
    //    approval, made by the engine before the approval is recorded. The
    //    Environment's release rules are its built-in rule for an
    //    Environment approval gate, under the rules resolved at 0.; the
    //    org's and Project's `gate.resolve` Policies are evaluated next to
    //    it. A deny refuses the approval; an unmet requirement holds the
    //    gate.
    // A held gate (its Environment's rules cannot be resolved) still takes
    // the approval, and answers with the reason after recording it.
    let protection = governance.as_ref();
    let rules = match (&ctx, protection) {
        (Some(c), Some(p)) if approval_gate => Some((c, p)),
        _ => None,
    };
    let checkpoint = if rules.is_some() || st.policies.is_some() {
        policy_checkpoints::GateResolveFacts::load(
            st.db.as_ref(),
            st.identities.as_deref(),
            st.policies.as_deref(),
            &run,
            &step,
            ctx.as_ref(),
            approval_gate,
        )
        .await
        .map_err(ApiError::Db)?
        .filter(|f| rules.is_some() || f.has_policies())
    } else {
        None
    };
    let now = st.clock.now().await.0;
    // An approval that no longer counts is left out, and while the gate
    // does not release the rule says why (flow audit 0.14.0 L9).
    let release_rule = |approvals: &[String], uncounted: &[String]| {
        rules.map(|(c, p)| {
            let mut release = scarab_policy::environment_rules::gate_release(
                scarab_policy::environment_rules::GateReleaseFacts {
                    git_ref: &c.git_ref,
                    protection: p,
                    approvals,
                    wait_began_ms: wait_began,
                    now_ms: now,
                },
            );
            if let scarab_policy::decision::PolicyOutcome::Requires { messages } =
                &mut release.result.outcome
            {
                messages.extend(uncounted.iter().cloned());
            }
            release
        })
    };
    let decide = |(approvals, uncounted): (Vec<String>, Vec<String>)| {
        let release = release_rule(&approvals, &uncounted);
        let checkpoint = checkpoint.as_ref();
        let actor = policy_checkpoints::Named {
            id: principal.subject.clone(),
            handle: principal.handle().to_string(),
        };
        let st = &st;
        async move {
            let decision = match checkpoint {
                Some(f) => {
                    // A Policy reads handles, with the ids beside them.
                    let people = st.people(approvals.iter().map(String::as_str)).await;
                    let named: Vec<policy_checkpoints::Named> = approvals
                        .iter()
                        .map(|a| policy_checkpoints::Named {
                            id: a.clone(),
                            handle: people.handle(a),
                        })
                        .collect();
                    Some(
                        f.decide(
                            &actor,
                            &named,
                            now,
                            release.as_ref().map(|r| r.result.clone()),
                        )
                        .await
                        .map_err(ApiError::Db)?,
                    )
                }
                None => None,
            };
            Ok::<_, ApiError>((approvals, release, decision))
        }
    };
    let counting = ApprovalCounting {
        st: &st,
        run: &run,
        step: &step,
        ctx: ctx.as_ref().filter(|_| approval_gate),
        actor: &principal.subject,
    };
    let Count {
        counted: mut prospective,
        reasons: uncounted,
        actor_uncounted,
    } = counting.counted().await?;
    if !prospective.contains(&principal.subject) {
        prospective.push(principal.subject.clone());
    }
    let mut decided = decide((prospective, uncounted)).await?;
    if let (Some(f), Some(decision)) = (&checkpoint, &decided.2) {
        if decision.is_denied() {
            let messages = decision.attributed_messages();
            f.record(st.policies.as_deref(), decision.clone(), now)
                .await
                .map_err(ApiError::Db)?;
            return Err(ApiError::Denied(format!(
                "the approval is refused: {}",
                messages.join("; ")
            )));
        }
    }

    // 2. Record this principal's approval of the wait — append-only, no
    //    resume, idempotent per (step, subject). A gate that stopped taking
    //    approvals since the check above, or whose wait closed, is a 409,
    //    and NO phantom `GateApproved` is appended. An earlier approval of
    //    the actor's that does not count is recorded again, so the timer
    //    release judges the approval given now, as this route does.
    let (db, clock, by, via) = (
        st.db.as_ref(),
        st.clock.as_ref(),
        principal.subject.as_str(),
        caller.delegation_trail(),
    );
    rerun_outcome(if actor_uncounted {
        scarab_engine::record_gate_approval_again(db, clock, &run, &step, by, via, Some(&wait))
            .await
    } else {
        scarab_engine::record_gate_approval(db, clock, &run, &step, by, via, Some(&wait)).await
    })?;

    // If the gate is already released, this is a late/duplicate approval — the
    // deploy already happened; nothing more to do (avoids double history).
    let released_already = st
        .db
        .steps_of_run(&run)
        .await
        .map_err(ApiError::Db)?
        .iter()
        .any(|s| s.step == step && s.status == StepStatus::Succeeded);
    if released_already {
        return Ok((
            StatusCode::ACCEPTED,
            Json(GateApprovalDto {
                released: true,
                approvals: None,
                releases_at: None,
                note: None,
            }),
        )
            .into_response());
    }

    // 3. The accumulated approvers, as recorded; the governing Environment's
    //    rules were resolved at 0., NOW rather than at Run creation: an
    //    admin's change since — tightened rules, a withdrawn eligibility, a
    //    deleted Environment — governs the release. Another approval recorded
    //    since the decision was made changes the approvals: decide again.
    let Count {
        counted: approvers,
        reasons: uncounted,
        ..
    } = counting.counted().await?;
    if let Some(why) = held {
        return Err(why);
    }
    if approvers != decided.0 {
        decided = decide((approvers, uncounted)).await?;
    }
    let (approvers, release, decision) = decided;
    if let (Some(f), Some(decision)) = (&checkpoint, decision) {
        // A deny is enforced here as at 1.: a decision made again over
        // approvals recorded since can deny where the first allowed (a
        // Policy over who approved). The approval stays recorded, as on a
        // held gate; the gate does not release.
        let denied = decision.is_denied().then(|| decision.attributed_messages());
        f.record(st.policies.as_deref(), decision, now)
            .await
            .map_err(ApiError::Db)?;
        if let Some(messages) = denied {
            return Err(ApiError::Denied(format!(
                "approval recorded, but the gate does not release: {}",
                messages.join("; ")
            )));
        }
    }

    // 4. An Environment approval gate releases only when the release rule
    //    passes: the required approvals are in, the ref is still allowed,
    //    and the wait timer has run out. A plain gate releases now.
    if let Some(release) = release {
        let Some(met) = release.met else {
            return Ok((
                StatusCode::ACCEPTED,
                Json(GateApprovalDto {
                    released: false,
                    approvals: Some(counted_handles(&st, &rule, &approvers).await),
                    releases_at: None,
                    note,
                }),
            )
                .into_response());
        };
        // ADR-0078 §4: the approvals are in. Record them with the approver
        // set they met (what each launch behind the gate checks again) and
        // when the wait timer, counted on the gate's wait clock, runs out.
        let recorded = scarab_engine::environment_approval_met(
            &st.db.events(&run).await.map_err(ApiError::Db)?,
            &step,
        );
        let recorded = match recorded {
            Some(r) => Some((
                people::canonical_approver_set(st.identities.as_deref(), &r.approvers).await,
                r.required,
                r.release_at,
            )),
            None => None,
        };
        // Fenced on the wait, like the approval: a record appended after a
        // Rerun closed the wait would let the next wait release on the
        // timer with none of its own approvals.
        if recorded
            .as_ref()
            .map(|(approvers, required, release_at)| (approvers, *required, *release_at))
            != Some((&met.approvers, met.required, met.release_at))
            && !st
                .db
                .append_on_open_wait(
                    &run,
                    &step,
                    &wait,
                    &EventKind {
                        version: EVENT_VERSION,
                        run: run.clone(),
                        kind: EventPayload::EnvironmentApprovalMet {
                            step: step.clone(),
                            approvers: met.approvers,
                            required: met.required,
                            release_at: met.release_at,
                        },
                        at: Timestamp(now),
                    },
                )
                .await
                .map_err(ApiError::Db)?
        {
            return Err(stale_wait(&step, &wait));
        }
        if release.result.outcome != scarab_policy::decision::PolicyOutcome::Passed {
            // The scheduler releases the gate when the timer runs out.
            return Ok((
                StatusCode::ACCEPTED,
                Json(GateApprovalDto {
                    released: false,
                    approvals: Some(counted_handles(&st, &rule, &approvers).await),
                    releases_at: Some(met.release_at),
                    note: None,
                }),
            )
                .into_response());
        }
    }

    // 5. Finalize the gate's wait and resume the run (exactly-once).
    rerun_outcome(
        scarab_engine::release_gate(st.db.as_ref(), st.clock.as_ref(), &run, &step, Some(&wait))
            .await,
    )?;

    // Derive `released` from the real post-release state rather than assuming:
    // `release_gate` swallows a non-Pending CAS as an exactly-once no-op, so a
    // bare `Ok(())` does not by itself prove a transition. The gate is released
    // iff its step is now `Succeeded`.
    let released = st
        .db
        .steps_of_run(&run)
        .await
        .map_err(ApiError::Db)?
        .iter()
        .any(|s| s.step == step && s.status == StepStatus::Succeeded);

    Ok((
        StatusCode::ACCEPTED,
        Json(GateApprovalDto {
            released,
            approvals: Some(counted_handles(&st, &rule, &approvers).await),
            releases_at: None,
            note: None,
        }),
    )
        .into_response())
}

/// The refusal of a decision about wait `wait` of gate `step`, which is no
/// longer the gate's open wait: 409.
fn stale_wait(step: &StepId, wait: &AttemptId) -> ApiError {
    ApiError::Conflict(
        scarab_engine::RerunError::StaleWait {
            step: step.clone(),
            wait: wait.clone(),
        }
        .to_string(),
    )
}

/// Reject a waiting gate: fail its open wait with a reason.
///
/// The body names the wait (`attempt`) and the reason; a wait that is no
/// longer open (a Rerun or a retry closed it) is a 409, and the fail is
/// fenced on that wait.
///
/// For any gate — `manual`, `timer` or `external` — that is pending and
/// reached (every step it needs has succeeded or is an allowed failure; slice
/// b, criteria 2 and 3).
/// The gate's Attempt fails with
/// the reason and the rejecting principal, its dependents are skipped, and the
/// run ends `failed`; retrying the gate opens a new wait that asks again.
///
/// Authz'd as a run write, the same as approve. A reject only ever stops a
/// deploy — any writer can already cancel the run — so it does NOT consult the
/// Environment's approver rules, and it works when the Environment is gone or
/// no longer admits the project: the clean way out of a held gate.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/gates/{step}/reject",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "the gate step's key (preferred) or its authored step id, percent-encoded")
    ),
    request_body = RejectGateRequest,
    responses(
        (status = 202, description = "this call rejected the gate: `{\"rejected\": true}`"),
        (status = 400, description = "a body without `attempt` or `reason`, with another key, or a missing, empty or over-long reason"),
        (status = 404, description = "no such run or step"),
        (status = 409, description = "not a rejectable gate, not pending, not reached yet, or `attempt` is not the gate's open wait")
    )
)]
pub(crate) async fn reject_gate(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    body: Bytes,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, scope.as_ref()).await?;
    let req: RejectGateRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("bad reject body: {e}")))?;
    let reason = gate_reject_reason(&req.reason)?;
    gate_reject_outcome(
        scarab_engine::reject_gate(
            st.db.as_ref(),
            st.clock.as_ref(),
            &run,
            &StepId(step),
            scarab_engine::GateRejection {
                by: &caller.principal.subject,
                reason,
                via: caller.delegation_trail(),
                wait: Some(&AttemptId(req.attempt)),
            },
        )
        .await,
    )?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "rejected": true })),
    )
        .into_response())
}

/// Map a [`scarab_engine::reject_gate`] outcome: `Ok(false)` (a racing
/// resolver got there first) is a 409 like any other not-pending gate.
fn gate_reject_outcome(res: Result<bool, scarab_engine::RerunError>) -> Result<(), ApiError> {
    match rerun_outcome(res)? {
        true => Ok(()),
        false => Err(ApiError::Conflict(
            "the gate is no longer awaiting a verdict".into(),
        )),
    }
}

/// HTTP header carrying an external-gate release token (`sha256=<hex>`).
pub(crate) const GATE_TOKEN_HEADER: &str = "x-scarab-gate-token";

/// `POST /v1/runs/{id}/gates/{step}/release` body: an external gate's
/// verdict on one wait. `passed: true` releases the gate; `passed: false`
/// fails it with `reason`. A key other than these three is 400 (flow audit
/// B1): a misspelt `pass` must not release. The server reads a body as a
/// `SentVerdict`; this type is the published schema, closed to other keys
/// as that one is.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ExternalGateVerdict {
    /// `false` fails the gate; `true` releases it.
    pub passed: bool,
    /// Why the gate failed — required (1 to 1024 bytes, trimmed) with
    /// `passed: false`; ignored on a release.
    pub reason: Option<String>,
    /// The wait this verdict answers: the id of the gate's open attempt, the
    /// `id` of the last entry of the gate step's `attempt_list` in
    /// `GET /v1/runs/{id}`, read once when the caller starts to decide and
    /// sent on every retry.
    /// That read needs an API credential; the gate token does not grant it.
    /// A wait that is not the gate's open wait is 409 and changes nothing,
    /// except a repeat of the release that released the gate. A verdict
    /// without it, `null` included, is 400.
    pub attempt: String,
}

/// An [`ExternalGateVerdict`] as sent. `attempt` may be missing or `null`
/// here so that leaving it out is answered with how to get it, not with
/// serde's "missing field".
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SentVerdict {
    passed: bool,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    attempt: Option<String>,
}

/// The refusal of a token verdict on run `run`'s gate that names no wait:
/// 400, saying where the wait id comes from.
fn attempt_missing(run: &RunId) -> ApiError {
    ApiError::BadRequest(format!(
        "the verdict must name `attempt`, the wait it answers: send \
         `{{\"passed\": true, \"attempt\": \"<id>\"}}`. The id is the `id` of the last entry \
         of the gate step's `attempt_list` in `GET /v1/runs/{run}`, which needs an API credential \
         (the gate token does not grant it). Read it once when your tool starts to decide \
         and send the same id on every retry. See \
         https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#releasing-an-external-gate",
        run = run.0
    ))
}

/// Release an external gate with its token
///
/// Release an **external** gate by presenting its token — the path an
/// outside system (a deploy webhook, a change-management tool) uses instead of an
/// interactive approval. The token, in `x-scarab-gate-token`, is
/// `sha256=<hex of HMAC-SHA256(SCARAB_GATE_TOKEN_SECRET, "{run}:{step}")>`,
/// where `{step}` is the gate's authored step id even when the path names
/// it by its key; verified in constant time, before the step is looked up;
/// no per-gate storage. The endpoint is 404 when no token secret is
/// configured, and only releases gates of kind `external` (manual gates
/// stay approval-only). In a Deploy Run, the gate is
/// held (409) when the run's Environment no longer exists or no longer admits
/// its Project — the same check `approve_gate` makes. The token
/// proves who is releasing, not that the deploy is still allowed.
///
/// The body names the wait it answers (`attempt`) and `passed`; a wait no
/// longer open is 409 and changes nothing. `{"passed": false, "reason":
/// "…", "attempt": "…"}` rejects the gate instead (journalled `by
/// external:{step}`). A fail is never held — it only stops the deploy — so
/// it skips the Environment check.
/// No body, a body without `passed` or `attempt` (`null` included), or one
/// with a key other than `passed`, `reason` and `attempt`, is 400 and
/// changes nothing. Each of these is answered only after the token and the
/// gate's kind are checked, so a caller without a valid token learns
/// nothing new from them.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/gates/{step}/release",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "the gate step's key (preferred) or its authored step id, percent-encoded")
    ),
    request_body(content = ExternalGateVerdict, description = "external gate (`x-scarab-gate-token`): `{\"passed\": true, \"attempt\": \"…\"}` releases the gate; `{\"passed\": false, \"reason\": \"…\", \"attempt\": \"…\"}` fails it; no key but `passed`, `reason` and `attempt`. Plugin gate (a plugin's `scarab-api` bearer token): a `PluginGateRelease`, `{\"attempt\", \"passed\": true, \"outputs\": {…}}` or `{\"attempt\", \"passed\": false, \"reason\": \"…\"}`"),
    responses(
        (status = 202, description = "gate released (or, with a fail body, failed)"),
        (status = 400, description = "no body, malformed body, a body without `passed` or `attempt` (`null` included) or with another key (the message names it), or a fail without a 1..1024-byte reason"),
        (status = 401, description = "bad or missing token (checked before the step is looked up and before the body is read)"),
        (status = 404, description = "no such external gate, or token release disabled"),
        (status = 409, description = "the gate is not pending or not reached yet, the body's `attempt` is not the gate's open wait, or (a release) the run's Environment no longer exists or no longer admits its project, or (a plugin's pass) a connection the wait chose is unbound (`connection_unbound`) or suspended (`connection_suspended`)")
    )
)]
pub(crate) async fn release_gate_external(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    // A plugin answering one of its own gates (ADR-0076 §7) presents its
    // `scarab-api` token, never a gate token.
    if crate::api::plugin::gates::is_plugin_call(&headers) {
        let st = crate::plugin::state::PluginState::from_ref(&st);
        return crate::api::plugin::gates::release(&st, &headers, &id, &step, &body).await;
    }
    let (run, step) = (RunId(id), StepId(step));
    let verdict = read_external_verdict(&st, &headers, &run, &step, &body).await?;
    decide_external_verdict(&st, &run, &step, verdict).await
}

/// Check the gate token, that the step is an external gate, and read the
/// verdict body, in that order.
async fn read_external_verdict(
    st: &AppState,
    headers: &HeaderMap,
    run: &RunId,
    step: &StepId,
    body: &[u8],
) -> Result<ExternalGateVerdict, ApiError> {
    // Token release is opt-in: without a configured secret the endpoint 404s.
    let Some(secret) = st.gate_token_secret.as_ref() else {
        return Err(ApiError::NotFound);
    };

    // Verify the token = HMAC(secret, "{run}:{authored step id}"),
    // constant-time, before anything about the step is answered: without a
    // valid token a caller learns nothing, not even whether the step is an
    // external gate. The path may name the step by its key; the token signs
    // its authored id either way.
    let message = format!("{}:{}", run.0, step.0);
    let token = headers.get(GATE_TOKEN_HEADER).and_then(|v| v.to_str().ok());
    scarab_forge_github::verify_signature(secret, message.as_bytes(), token)
        .map_err(|_| ApiError::Unauthorized)?;

    // Only external gates are token-releasable; manual/timer are not.
    let is_external = st
        .db
        .steps_of_run(run)
        .await?
        .iter()
        .any(|s| &s.step == step && s.gate_kind.as_deref() == Some("external"));
    if !is_external {
        return Err(ApiError::NotFound);
    }

    // The body comes last: a verdict names its wait, so no body (a proxy
    // that dropped a fail body included) is refused, never a release.
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err(attempt_missing(run));
    }
    let sent: SentVerdict = serde_json::from_slice(body)
        .map_err(|e| ApiError::BadRequest(format!("bad gate verdict body: {e}")))?;
    let Some(attempt) = sent.attempt else {
        return Err(attempt_missing(run));
    };
    Ok(ExternalGateVerdict {
        passed: sent.passed,
        reason: sent.reason,
        attempt,
    })
}

/// Act on a token verdict that [`read_external_verdict`] accepted.
async fn decide_external_verdict(
    st: &AppState,
    run: &RunId,
    step: &StepId,
    verdict: ExternalGateVerdict,
) -> Result<StatusCode, ApiError> {
    // The wait the verdict answers: a stale one is the engine's StaleWait,
    // a 409.
    let wait = AttemptId(verdict.attempt);
    // A fail verdict: reject with the reason. Never held by the
    // Environment — it only stops the deploy.
    if !verdict.passed {
        let reason = gate_reject_reason(verdict.reason.as_deref().unwrap_or_default())?;
        gate_reject_outcome(
            scarab_engine::reject_gate(
                st.db.as_ref(),
                st.clock.as_ref(),
                run,
                step,
                scarab_engine::GateRejection {
                    by: &format!("external:{}", step.0),
                    reason,
                    via: None,
                    wait: Some(&wait),
                },
            )
            .await,
        )?;
        return Ok(StatusCode::ACCEPTED);
    }

    // Only after the token verifies: an unauthenticated caller learns nothing
    // about the Environment. The rules themselves are not evaluated — the
    // token IS this gate's approval (ADR-0034) — only whether the deploy may
    // still proceed at all.
    let ctx = st.db.run_deploy_context(run).await?;
    let release = GateRelease::check(
        st.db.as_ref(),
        st.environment_governance.as_deref(),
        st.libraries.as_deref(),
        ctx.as_ref(),
        run,
        step,
        "the gate cannot release",
    )
    .await;
    release.environment?;
    // ADR-0076 §6: nor does one inlined from a yanked library version.
    release.step?;

    rerun_outcome(
        scarab_engine::release_gate(st.db.as_ref(), st.clock.as_ref(), run, step, Some(&wait))
            .await,
    )?;
    Ok(StatusCode::ACCEPTED)
}

/// The distinct principals who have approved a `manual` gate `step` in its
/// CURRENT wait, in approval order (ADR-0037) — approvals given before the
/// gate's latest re-arm (an expired wait that was retried) do not count. One
/// definition, shared with the engine's dedup: [`scarab_engine::gate_approvers`].
fn gate_approvers(events: &[EventKind], step: &StepId) -> Vec<String> {
    scarab_engine::gate_approvers(events, step)
}

/// [`gate_approvers`] of `run`'s gate `step`, each mapped to the id of the
/// Principal it names (ADR-0080 §3): an approval recorded under a handle
/// before the upgrade and one recorded under the id count as one person,
/// and both compare with an approver list of ids.
async fn current_gate_approvers(
    st: &AppState,
    run: &RunId,
    step: &StepId,
) -> Result<Vec<String>, ApiError> {
    let events = st.db.events(run).await.map_err(ApiError::Db)?;
    Ok(people::canonical_ids(st.identities.as_deref(), &gate_approvers(&events, step)).await)
}

/// Which approvals of an Environment approval gate's current wait count
/// when an approval is recorded (flow audit 0.14.0 L9): one whose approver
/// no longer holds Write on the Project, or left the org after approving,
/// does not ([`ApproverStanding`]). The actor's own approval counts: they
/// were authorized as a write for it now, and an earlier approval of
/// theirs that does not count is recorded again, so the timer release
/// dates it now too ([`Count::actor_uncounted`]). With authentication off
/// every caller is an Owner, and every approval counts.
///
/// [`ApproverStanding`]: crate::base::approvers::approval_standing::ApproverStanding
struct ApprovalCounting<'a> {
    st: &'a AppState,
    run: &'a RunId,
    step: &'a StepId,
    /// The Run's deploy context, on an Environment approval gate only.
    ctx: Option<&'a scarab_engine::DeployContext>,
    actor: &'a str,
}

/// What [`ApprovalCounting::counted`] found.
struct Count {
    /// The approvals that count (ids).
    counted: Vec<String>,
    /// Why each other one does not, naming its approver by handle.
    reasons: Vec<String>,
    /// The actor approved this wait before, and that approval does not
    /// count (pre-release verification 0.14.0 F4): their approval now is
    /// recorded again ([`scarab_engine::record_gate_approval_again`]).
    actor_uncounted: bool,
}

impl ApprovalCounting<'_> {
    async fn counted(&self) -> Result<Count, ApiError> {
        let mut counted = current_gate_approvers(self.st, self.run, self.step).await?;
        let ports = crate::auth::AuthState::auth_ports(self.st);
        let Some(ctx) = self.ctx.filter(|_| ports.sessions.is_some()) else {
            return Ok(Count {
                counted,
                reasons: Vec::new(),
                actor_uncounted: false,
            });
        };
        let owners: Vec<String> = ports
            .oauth_providers
            .iter()
            .flat_map(|p| p.owners().iter().cloned())
            .collect();
        let standing = crate::base::approvers::approval_standing::ApproverStanding {
            rbac: ports.rbac,
            identities: ports.identities,
            owners: &owners,
            security_events: self.st.security_events.as_deref(),
        };
        let events = self.st.db.events(self.run).await.map_err(ApiError::Db)?;
        let (actor, uncounted): (Vec<_>, Vec<_>) = standing
            .uncounted(&events, self.step, &ctx.org, &ctx.project, &ctx.environment)
            .await
            .map_err(ApiError::Unavailable)?
            .into_iter()
            .partition(|u| u.approver == self.actor);
        counted.retain(|a| !uncounted.iter().any(|u| &u.approver == a));
        let people = self
            .st
            .people(uncounted.iter().map(|u| u.approver.as_str()))
            .await;
        let reasons = uncounted
            .iter()
            .map(|u| u.reason(&people.handle(&u.approver), &ctx.org, &ctx.project))
            .collect();
        Ok(Count {
            counted,
            reasons,
            actor_uncounted: !actor.is_empty(),
        })
    }
}

/// `approvers` (ids) as the handles people read.
async fn approval_handles(st: &AppState, approvers: &[String]) -> Vec<String> {
    st.people(approvers.iter().map(String::as_str))
        .await
        .handles(approvers)
}

/// The handles of the `approvals` (ids) that count under `rule`: on an
/// Environment approval gate with approvers, an approval recorded from
/// someone who is not, or no longer, one of them is left out. Anyone with
/// write may approve a plain or Fork Run approval gate, and a held gate's
/// approvers are not known, so all of theirs are kept.
async fn counted_handles(
    st: &AppState,
    rule: &ApprovalRule<'_>,
    approvals: &[String],
) -> Vec<String> {
    let counted: Vec<String> = approvals
        .iter()
        .filter(|a| match rule {
            ApprovalRule::Approvers(p) | ApprovalRule::SomebodyElse(p) => p.counts_approval_of(a),
            ApprovalRule::Plain | ApprovalRule::Held => true,
        })
        .cloned()
        .collect();
    approval_handles(st, &counted).await
}

/// The refusal of an approval from `who`, who is not one of
/// `environment`'s approvers: 403 `not_an_approver`. It does not name the
/// approvers: this route takes Write on the repository, and the
/// Environment's approvers are read with Read on the org, which a Project
/// role or a repository's API token does not give.
fn not_an_approver(who: &str, environment: &str) -> ApiError {
    ApiError::Coded {
        status: StatusCode::FORBIDDEN,
        code: "not_an_approver",
        message: format!(
            "`{who}` is not an approver of `{environment}`, so their approval would not count"
        ),
    }
}

/// The refusal of an approval from `who`, who started or reran the Run, where
/// `environment` does not count that (ADR 0112): 403 `self_approval_refused`.
/// `nobody_left` says that no other approver can release the gate.
fn self_approval_refused(who: &str, environment: &str, nobody_left: bool) -> ApiError {
    let next = if nobody_left {
        "No other approver can release this gate: ask an admin to add one, or reject it"
    } else {
        "Somebody else must approve"
    };
    ApiError::Coded {
        status: StatusCode::FORBIDDEN,
        code: "self_approval_refused",
        message: format!(
            "`{who}` started or reran this Run, so their approval of `{environment}` does not \
             count. {next}"
        ),
    }
}

/// Whether a `manual` gate is an **Environment approval gate** (ADR-0078
/// §1): its Run is one an Environment governs (`governed`: it has a deploy
/// context) and Run creation marked its stored Step `spec` one. A Step that
/// cannot be read counts as one: fail-closed, the approvers are asked. A
/// Fork Run approval gate never is.
pub(crate) fn is_environment_approval_gate(
    governed: bool,
    spec: Option<&scarab_pipeline::StepSpec>,
) -> bool {
    governed && spec.is_none_or(scarab_pipeline::StepSpec::counts_as_environment_approval_gate)
}

/// Whether `step` of `run`, a Run an Environment governs, is an Environment
/// approval gate (ADR-0078 §1), as Run creation marked it in the stored IR
/// ([`scarab_pipeline::StepSpec::counts_as_environment_approval_gate`]). A
/// Run whose stored IR cannot be read, or that has no such Step, counts as
/// one: fail-closed, the approvers are asked.
async fn stored_environment_approval_gate(
    st: &AppState,
    run: &RunId,
    step: &StepId,
) -> Result<bool, ApiError> {
    let ir = st
        .db
        .run_ir(run)
        .await?
        .and_then(|ir| serde_json::from_value::<scarab_pipeline::PipelineIr>(ir).ok());
    Ok(is_environment_approval_gate(
        true,
        ir.as_ref()
            .and_then(|ir| ir.steps.iter().find(|s| s.id == step.0)),
    ))
}
