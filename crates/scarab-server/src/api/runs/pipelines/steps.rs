//! The Steps a pipeline's Run would have, read before there is one: what the
//! Run pipeline page draws as a graph.

use scarab_pipeline::PipelineIr;
use scarab_policy::environment_rules::gate_requirement;
use serde::Serialize;
use utoipa::ToSchema;

use crate::api::runs::run_origin::OriginLinkDto;
use crate::launch::admission::before_approval_ir;
use crate::launch::governance::{
    admission_refusal_message, resolve_governance, AdmissionPorts, AdmissionRefusal,
};
use crate::launch::origin::TriggerError;

/// One Step or gate of a pipeline, before a Run of it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PipelineStepDto {
    pub id: String,
    /// The Steps this one waits for, by id.
    pub needs: Vec<String>,
    /// The gate kind (`manual`, `timer`, `external`, `plugin`), for a gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// The Environment's approvers release this gate. True also for the gate
    /// the Environment adds itself, whose `origin` has kind `environment`.
    pub environment_approval_gate: bool,
    /// Marked `deploy: true`.
    pub deploy: bool,
    /// The chain of `invoke`s the Step came through, outermost first. Empty
    /// for a Step written in the pipeline file.
    pub origin: Vec<OriginLinkDto>,
}

/// The Environment a pipeline names, as its next Run meets it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct PipelineEnvironmentDto {
    pub name: String,
    /// How many people have to approve. Absent when the number is not known
    /// before the Run, for example when a group is an approver and one
    /// person can approve for more than one of them; and when nobody has to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approvals: Option<u32>,
    /// A Run started by hand needs a reason.
    pub reason_required: bool,
}

/// The Steps of one pipeline, and its Environment.
pub(crate) struct PlannedRun {
    pub(crate) steps: Vec<PipelineStepDto>,
    pub(crate) environment: Option<PipelineEnvironmentDto>,
    /// Why the Environment would refuse the Run.
    pub(crate) refused: Option<String>,
}

impl PlannedRun {
    /// The Steps and the Environment's name as the file has them.
    pub(crate) fn as_written(ir: &PipelineIr) -> Self {
        PlannedRun {
            steps: steps(ir),
            environment: ir.environment.as_ref().map(|name| PipelineEnvironmentDto {
                name: name.clone(),
                approvals: None,
                reason_required: false,
            }),
            refused: None,
        }
    }
}

/// What the Run `event` starts of `ir` would hold: its Steps, with the
/// approval gate its Environment adds, or why the Environment would refuse
/// it. Decided by the functions Run creation uses, but before the launch
/// parameters are known: a Step its `when:` or an input leaves out of the Run
/// is still here. The checks that read the parameters, and the org's
/// Policies, are made only when the Run is started.
pub(crate) async fn planned_run(
    db: &dyn scarab_engine::Db,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
    repo: &scarab_forge::RepoRef,
    ir: &PipelineIr,
) -> Result<PlannedRun, TriggerError> {
    let mut planned = PlannedRun::as_written(ir);
    let refused = |refusal: &AdmissionRefusal| {
        Some(admission_refusal_message(refusal, &repo.owner, &repo.name))
    };
    let gov = match resolve_governance(ports.governance, event, ir, repo).await? {
        Ok(gov) => gov,
        Err(refusal) => {
            planned.refused = refused(&refusal);
            return Ok(planned);
        }
    };
    let Some(protection) = gov.protection() else {
        return Ok(planned);
    };
    if let Some(shown) = &mut planned.environment {
        shown.approvals = protection.approvals_known_before_a_run();
        shown.reason_required = protection.require_reason;
    }
    // The reason is typed after this is read.
    if protection
        .admit_run(event.protection_ref().as_deref(), true, true)
        .is_err()
    {
        planned.refused = refused(&AdmissionRefusal::RefNotAllowed);
        return Ok(planned);
    }
    let mut ports = ports.for_run(repo, &gov);
    let ir = before_approval_ir(db, event, ir, &gov, &mut ports.identities).await?;
    let required = gate_requirement(
        &ir,
        gov.environment().unwrap_or_default(),
        Some(protection),
        &scarab_pipeline::GuardedOff::none(),
    );
    // A `when:` may leave out the very Step it is refused for.
    if ir.steps.iter().all(|s| s.when.is_none()) {
        planned.refused = required.refusal;
    }
    // With no approvers, every `manual` gate is released by anyone with
    // write, so none is an approval of the Environment's.
    let approvers = !protection.approvers.is_empty();
    planned.steps = steps(&required.ir);
    for step in &mut planned.steps {
        step.environment_approval_gate &= approvers;
    }
    Ok(planned)
}

fn steps(ir: &PipelineIr) -> Vec<PipelineStepDto> {
    ir.steps
        .iter()
        .map(|s| PipelineStepDto {
            id: s.id.clone(),
            needs: s.needs.0.clone(),
            gate: s.gate_kind().map(str::to_string),
            environment_approval_gate: s.environment_approval_gate == Some(true),
            deploy: s.deploy,
            origin: s
                .origin
                .iter()
                .map(|o| OriginLinkDto {
                    kind: serde_json::to_value(o.kind)
                        .ok()
                        .and_then(|k| k.as_str().map(str::to_string))
                        .unwrap_or_default(),
                    name: o.name.clone(),
                    source: o.source.clone(),
                    content_hash: o.content_hash.clone(),
                    yanked: false,
                })
                .collect(),
        })
        .collect()
}
