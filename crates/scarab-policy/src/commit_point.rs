//! The **commit point** of a Run in a `replace-waiting` concurrency group
//! (ADR-0092 §2): the gates and Steps after which a newer Run of the group no
//! longer replaces it. Run creation decides them once and stores them with
//! the Run.

use scarab_pipeline::PipelineIr;

use crate::run_create::uses_environment_authority;

/// The ids, in Pipeline order, of the gates and Steps of `ir` that are its
/// commit point: a gate counts once released, a Step once it has an Attempt.
///
/// In a Run an Environment governs (`governed`), its Environment approval
/// gates and every Step that uses the Environment's authority, which
/// includes every Deploy Step and, when the Pipeline is marked
/// `deploy: true`, every non-gate Step. In any other Run, its Deploy Steps,
/// or every non-gate Step when the Pipeline is marked. Empty for a Run that
/// is neither governed nor a Deploy Run: nothing in it is a commit point.
pub fn commit_points(ir: &PipelineIr, governed: bool) -> Vec<String> {
    ir.steps
        .iter()
        .filter(|s| {
            if governed {
                s.counts_as_environment_approval_gate() || uses_environment_authority(ir, s)
            } else {
                !s.is_gate() && (s.deploy || ir.deploy)
            }
        })
        .map(|s| s.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ir(yaml: &str) -> PipelineIr {
        scarab_pipeline::compile_yaml(yaml).expect("compiles")
    }

    #[test]
    fn a_governed_run_counts_its_approval_gate_and_authority_steps() {
        let mut ir = ir("environment: prod\nsteps:\n  - { id: plan, image: a }\n  - { id: approve, gate: manual, needs: [plan] }\n  - { id: apply, image: a, needs: [approve], deploy: true }\n");
        crate::approval_gate::mark_environment_approval_gates(&mut ir);
        assert_eq!(commit_points(&ir, true), ["approve", "apply"]);
    }

    #[test]
    fn an_ungoverned_run_counts_its_deploy_steps_only() {
        let ir = ir("steps:\n  - { id: plan, image: a }\n  - { id: approve, gate: manual, needs: [plan] }\n  - { id: apply, image: a, needs: [approve], deploy: true }\n");
        assert_eq!(commit_points(&ir, false), ["apply"]);
    }

    #[test]
    fn a_marked_pipeline_counts_every_non_gate_step() {
        let ir = ir("deploy: true\nsteps:\n  - { id: plan, image: a }\n  - { id: approve, gate: manual, needs: [plan] }\n");
        assert_eq!(commit_points(&ir, false), ["plan"]);
    }

    #[test]
    fn a_run_neither_governed_nor_deploy_has_none() {
        let ir = ir("steps:\n  - { id: test, image: a }\n");
        assert!(commit_points(&ir, false).is_empty());
    }
}
