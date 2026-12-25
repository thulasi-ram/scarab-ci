//! The `gate.resolve` consultation (ADR-0075 §2, ADR-0078 §6): one
//! PolicyDecision per approval of a `manual` gate, holding the Environment's
//! release rules as a built-in rule
//! ([`gate_release`](scarab_policy::environment_rules::gate_release)) next
//! to the org's and Project's CEL Policies at `gate.resolve`.
//!
//! A deny refuses the approval before it is recorded. An unmet requirement
//! (approvals missing, the wait timer still running) holds the gate. When
//! the wait timer runs out, the Policies decide each approval again before
//! the gate releases. A gate's `approve_when` that is true is decided here
//! too (ADR-0091 §2), with no actor and the condition in the input: a deny
//! leaves the gate waiting for a person.

use scarab_engine::{Db, DbError, DeployContext, RunId, StepId};
use scarab_policy::decision::{PolicyDecision, PolicyResult};
use scarab_policy::evaluate::{evaluate_with_builtins, MatchContext};
use scarab_policy::gate_resolve::{self as gr, GateResolveInput};
use scarab_policy::policy::Checkpoint;
use scarab_policy::run_create::{self as rc, Org, Project, TriggerKind};
use scarab_policy::schema::{check_string_lengths, Capped, Timestamp};
use scarab_policy::store::{DecisionRecord, PolicyStore, StoredPolicy};

/// Who approves at `gate.resolve`: a person, or the gate's condition
/// (ADR-0091 §2).
enum Approver<'a> {
    Person(&'a Named),
    Condition(&'a scarab_engine::GateCondition),
}

/// The longest value text a condition's input holds; a longer value is cut
/// there and ends with `…`.
const MAX_CONDITION_VALUE: usize = scarab_policy::schema::MAX_FREE_TEXT_LEN - 3;

/// A Principal as a Policy input names it (ADR-0080 §4): the handle a rule's
/// literals compare, and the id beside it. For a reference that names no
/// Principal both are the reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Named {
    pub id: String,
    pub handle: String,
}

/// What a `gate.resolve` consultation of one gate knows besides the
/// approvals and the time.
pub(crate) struct GateResolveFacts {
    org: String,
    project: String,
    gate: Result<gr::GateUnderResolve, String>,
    run: gr::GateRun,
    stored: Vec<StoredPolicy>,
}

/// The Principal who started `run`, as Run creation recorded it beside the
/// trigger context: who dispatched it, or the Principal the forge account
/// that triggered it is linked to. `None` when it named none, and for a Run
/// created before it was recorded.
pub(crate) async fn run_started_by(db: &dyn Db, run: &RunId) -> Result<Option<Named>, DbError> {
    Ok(db.run_trigger_record(run).await?.and_then(|v| {
        let p = &v["started_by"];
        Some(Named {
            id: p["id"].as_str()?.to_string(),
            handle: p["handle"].as_str()?.to_string(),
        })
    }))
}

/// Who asked for the latest Rerun in `events`, the one that began the
/// current Take (an id, or a handle in history recorded before ids).
/// `None` with no Rerun, or one recorded with authentication off.
fn latest_rerun_by(events: &[scarab_engine::EventKind]) -> Option<String> {
    events.iter().rev().find_map(|e| match &e.kind {
        scarab_engine::EventPayload::RunRerunRequested { by, .. } => Some(by.clone()),
        _ => None,
    })?
}

fn other(e: impl std::fmt::Display) -> DbError {
    DbError::Other(e.to_string())
}

impl GateResolveFacts {
    /// The facts for gate `step` of `run`, and the effective `gate.resolve`
    /// Policies of the Run's org and Project when `policies` is wired.
    /// `None` for a Run with no Project, which no Policy can match. Whoever
    /// reran the Run is named through `identities`.
    pub(crate) async fn load(
        db: &dyn Db,
        identities: Option<&dyn scarab_identity::IdentityStore>,
        policies: Option<&dyn PolicyStore>,
        run: &RunId,
        step: &StepId,
        deploy: Option<&DeployContext>,
        approval_gate: bool,
    ) -> Result<Option<GateResolveFacts>, DbError> {
        let Some((org, project)) = db.run_tenant(run).await? else {
            return Ok(None);
        };
        let stored = match policies {
            Some(p) => p
                .effective(&org, Some(&project), Checkpoint::GateResolve)
                .await
                .map_err(|e| other(format!("policy store: {e}")))?,
            None => Vec::new(),
        };
        let ir: Option<scarab_pipeline::PipelineIr> = db
            .run_ir(run)
            .await?
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| other(format!("the Run's stored pipeline cannot be read: {e}")))?;
        let gate = match ir
            .as_ref()
            .and_then(|ir| ir.steps.iter().find(|s| s.id == step.0).map(|s| (ir, s)))
        {
            None => Err(format!(
                "gate `{}` is not in the Run's stored pipeline",
                step.0
            )),
            Some((ir, spec)) => gate_of(ir, spec, approval_gate).map_err(|e| e.to_string()),
        };
        let started_by = run_started_by(db, run).await?;
        let restarted_by = match latest_rerun_by(&db.events(run).await?) {
            Some(by) => {
                let people = crate::base::people::People::lookup(identities, [by.as_str()]).await;
                Some(Named {
                    id: people.id(&by),
                    handle: people.handle(&by),
                })
            }
            None => None,
        };
        Ok(Some(GateResolveFacts {
            org,
            project,
            gate,
            run: gr::GateRun {
                id: run.0.clone(),
                r#ref: deploy.map(|c| c.git_ref.clone()),
                environment: deploy.map(|c| c.environment.clone()),
                started_by: started_by.as_ref().map(|p| p.handle.clone()),
                started_by_id: started_by.map(|p| p.id),
                restarted_by: restarted_by.as_ref().map(|p| p.handle.clone()),
                restarted_by_id: restarted_by.map(|p| p.id),
            },
            stored,
        }))
    }

    /// The decision for `actor`'s approval, with `approvals` the current
    /// wait's approvals (the actor's included) and `builtin` the Environment's
    /// release rule's result when it applies. CPU work, run off the async
    /// workers.
    pub(crate) async fn decide(
        &self,
        actor: &Named,
        approvals: &[Named],
        now_ms: i64,
        builtin: Option<PolicyResult>,
    ) -> Result<PolicyDecision, DbError> {
        self.decide_input(
            self.input(Approver::Person(actor), approvals, now_ms),
            builtin,
        )
        .await
    }

    /// The decision for an approval by `condition` (ADR-0091 §2): no actor,
    /// no approvals, no built-in rule (an Environment approval gate never
    /// has a condition).
    pub(crate) async fn decide_condition(
        &self,
        condition: &scarab_engine::GateCondition,
        now_ms: i64,
    ) -> Result<PolicyDecision, DbError> {
        self.decide_input(
            self.input(Approver::Condition(condition), &[], now_ms),
            None,
        )
        .await
    }

    async fn decide_input(
        &self,
        input: Result<serde_json::Value, String>,
        builtin: Option<PolicyResult>,
    ) -> Result<PolicyDecision, DbError> {
        let ctx = MatchContext {
            project: self.project.clone(),
            environment: self.run.environment.clone(),
            // `match.trigger_kinds` is refused outside `run.create`, so this
            // is never read.
            trigger_kind: TriggerKind::Manual,
        };
        let stored = self.stored.clone();
        tokio::task::spawn_blocking(move || {
            evaluate_with_builtins(
                Checkpoint::GateResolve,
                gr::SCHEMA_VERSION,
                input.as_ref().map_err(String::as_str),
                None,
                &ctx,
                &stored,
                builtin.into_iter().collect(),
            )
        })
        .await
        .map_err(other)
    }

    /// The decision at a release no one asked for, when the wait timer of
    /// a gate whose approvals met the rules runs out (flow audit 0.14.0 L9):
    /// each of `approvals` decided again as the actor, under the Policies
    /// as they are now, with no built-in rule (the release re-check has
    /// checked the Environment's rules). The first deny, or the last
    /// approval's allow. `None` with no approval or no Policy to evaluate.
    pub(crate) async fn decide_timer_release(
        &self,
        approvals: &[Named],
        now_ms: i64,
    ) -> Result<Option<PolicyDecision>, DbError> {
        if !self.has_policies() {
            return Ok(None);
        }
        let mut decided = None;
        for actor in approvals {
            let decision = self.decide(actor, approvals, now_ms, None).await?;
            let denied = decision.is_denied();
            decided = Some(decision);
            if denied {
                break;
            }
        }
        Ok(decided)
    }

    fn input(
        &self,
        approver: Approver<'_>,
        approvals: &[Named],
        now_ms: i64,
    ) -> Result<serde_json::Value, String> {
        let gate = self.gate.clone()?;
        let too_many = || {
            format!(
                "the gate has {} approvals, more than the {} a gate.resolve Policy can \
                 check",
                approvals.len(),
                gr::MAX_APPROVALS
            )
        };
        let input = GateResolveInput {
            org: Org {
                name: self.org.clone(),
            },
            project: Project {
                name: self.project.clone(),
            },
            gate,
            verdict: gr::Verdict::Release,
            actor: match approver {
                Approver::Person(actor) => Some(gr::Actor {
                    principal: actor.handle.clone(),
                    principal_id: Some(actor.id.clone()),
                }),
                Approver::Condition(_) => None,
            },
            condition: match approver {
                Approver::Condition(c) => Some(condition_input(c)?),
                Approver::Person(_) => None,
            },
            approvals: Capped::new(approvals.iter().map(|a| a.handle.clone()).collect())
                .ok_or_else(too_many)?,
            approval_ids: Some(
                Capped::new(approvals.iter().map(|a| a.id.clone()).collect())
                    .ok_or_else(too_many)?,
            ),
            run: self.run.clone(),
            time: Timestamp::from_unix_millis(now_ms)
                .ok_or_else(|| format!("the time {now_ms} is out of range"))?,
        };
        let value = serde_json::to_value(input).map_err(|e| e.to_string())?;
        check_string_lengths(&gr::schema(), &value).map_err(|e| {
            format!(
                "`{}` is {} bytes, more than the {} a gate.resolve Policy can check",
                e.path, e.len, e.max
            )
        })?;
        Ok(value)
    }

    /// Records `decision` when a store is wired: always when a Policy was
    /// evaluated, and when only the built-in rule was, too.
    pub(crate) async fn record(
        &self,
        policies: Option<&dyn PolicyStore>,
        decision: PolicyDecision,
        now_ms: i64,
    ) -> Result<Option<String>, DbError> {
        let Some(policies) = policies else {
            return Ok(None);
        };
        let record = self.decision_record(decision, now_ms);
        policies
            .record_decision(&record)
            .await
            .map(Some)
            .map_err(|e| other(format!("policy store: {e}")))
    }

    /// `decision`, made at `now_ms`, as the decision log records it, for a
    /// caller that writes it itself ([`record`](Self::record) writes it
    /// now).
    pub(crate) fn decision_record(&self, decision: PolicyDecision, now_ms: i64) -> DecisionRecord {
        DecisionRecord {
            id: uuid::Uuid::now_v7().to_string(),
            org: self.org.clone(),
            project: Some(self.project.clone()),
            run_id: Some(self.run.id.clone()),
            step_id: self.gate.as_ref().ok().map(|g| g.id.clone()),
            attempt: None,
            decision,
            at: now_ms,
        }
    }

    /// Whether a Policy is stored at `gate.resolve` for this Run.
    pub(crate) fn has_policies(&self) -> bool {
        !self.stored.is_empty()
    }
}

/// A condition as the `gate.resolve` input holds it: each value as JSON
/// text, cut at [`MAX_CONDITION_VALUE`] bytes.
fn condition_input(c: &scarab_engine::GateCondition) -> Result<gr::GateCondition, String> {
    let values = c
        .values
        .iter()
        .map(|(read, value)| {
            let mut text = value.to_string();
            if text.len() > MAX_CONDITION_VALUE {
                let mut end = MAX_CONDITION_VALUE;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
                text.push('…');
            }
            gr::ConditionRead {
                read: read.clone(),
                value: text.into(),
            }
        })
        .collect();
    Ok(gr::GateCondition {
        expression: c.expression.clone().into(),
        values: Capped::new(values).ok_or_else(|| {
            format!(
                "the condition reads {} values, more than the {} a gate.resolve Policy can check",
                c.values.len(),
                gr::MAX_CONDITION_READS
            )
        })?,
    })
}

/// The gate's part of the input. Its dependents are the Steps that need it
/// directly.
fn gate_of(
    ir: &scarab_pipeline::PipelineIr,
    spec: &scarab_pipeline::StepSpec,
    approval_gate: bool,
) -> Result<gr::GateUnderResolve, rc::CapExceeded> {
    let what = || format!("gate `{}`", spec.id);
    let dependents: Vec<String> = ir
        .steps
        .iter()
        .filter(|s| s.needs.0.contains(&spec.id))
        .map(|s| s.id.clone())
        .collect();
    Ok(gr::GateUnderResolve {
        id: spec.id.clone(),
        kind: rc::gate_kind(spec)?,
        origin: rc::origin_of(&spec.origin, &what)?,
        environment_approval_gate: approval_gate,
        dependents: rc::capped(dependents, &what, "dependent Steps")?,
    })
}
