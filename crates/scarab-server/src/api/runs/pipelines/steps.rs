//! The Steps a pipeline's Run would have, read before there is one: what the
//! Run pipeline page draws as a graph.

use scarab_pipeline::PipelineIr;
use scarab_policy::environment_rules::gate_requirement;
use serde::Serialize;
use utoipa::ToSchema;

use crate::api::runs::run_origin::OriginLinkDto;
use crate::launch::admission::before_approval_ir;
use crate::launch::governance::{resolve_governance, AdmissionPorts};
use crate::launch::origin::TriggerError;
use crate::launch::persist::DispatchKind;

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
}

/// The Steps of one pipeline, and its Environment.
pub(crate) struct PlannedRun {
    pub(crate) steps: Vec<PipelineStepDto>,
    pub(crate) environment: Option<PipelineEnvironmentDto>,
}

/// What a Run of `ir` started by hand from `git_ref` would hold: its Steps,
/// with the approval gate its Environment adds. Decided by the functions Run
/// creation uses, but before the launch parameters are known: a Step its
/// `when:` or an input leaves out of the Run is still here. Nothing is
/// refused: an Environment that would refuse the Run refuses it when it is
/// started, with its reason, and until then the Steps are shown as written.
pub(crate) async fn planned_run(
    db: &dyn scarab_engine::Db,
    ports: AdmissionPorts<'_>,
    actor: &str,
    repo: &scarab_forge::RepoRef,
    git_ref: &str,
    sha: &str,
    ir: &PipelineIr,
) -> Result<PlannedRun, TriggerError> {
    let event = DispatchKind::Manual.into_event(
        actor.to_string(),
        repo.clone(),
        git_ref.to_string(),
        sha.to_string(),
        None,
        false,
        None,
    );
    let mut environment = ir.environment.as_ref().map(|name| PipelineEnvironmentDto {
        name: name.clone(),
        approvals: None,
    });
    let Ok(gov) = resolve_governance(ports.governance, &event, ir, repo).await? else {
        return Ok(PlannedRun {
            steps: steps(ir),
            environment,
        });
    };
    let Some(protection) = gov.protection() else {
        return Ok(PlannedRun {
            steps: steps(ir),
            environment,
        });
    };
    if let Some(shown) = &mut environment {
        shown.approvals = protection.approvals_known_before_a_run();
    }
    let mut ports = ports.for_run(repo, &gov);
    let ir = before_approval_ir(db, &event, ir, &gov, &mut ports.identities).await?;
    let planned = gate_requirement(
        &ir,
        gov.environment().unwrap_or_default(),
        Some(protection),
        &scarab_pipeline::GuardedOff::none(),
    );
    // With no approvers, every `manual` gate is released by anyone with
    // write, so none is an approval of the Environment's.
    let approvers = !protection.approvers.is_empty();
    let mut steps = steps(&planned.ir);
    for step in &mut steps {
        step.environment_approval_gate &= approvers;
    }
    Ok(PlannedRun { steps, environment })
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
