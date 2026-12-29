//! The **commit point** of a Run in a `replace-waiting` concurrency group
//! (ADR-0092 §2): the gates and Steps after which a newer Run of the group no
//! longer replaces it. Run creation decides them once and stores them with
//! the Run.

use std::collections::BTreeSet;

use scarab_pipeline::PipelineIr;

use crate::approval_gate::{downstream, is_manual_gate};
use crate::run_create::needs_environment_approval;

/// The ids, in Pipeline order, of the gates and Steps of `ir` that are its
/// commit point: a gate counts once released, a Step once it has an Attempt.
///
/// The commit-point Steps: in a Run an Environment governs (`governed`),
/// every Step whose use of the Environment's authority needs an approval
/// ([`needs_environment_approval`]; a Step with only cloud identities usable
/// before approval changes nothing yet), which includes every Deploy Step and,
/// when the Pipeline is marked `deploy: true`, every
/// non-gate Step; in any other Run, its Deploy Steps, or every non-gate Step
/// when the Pipeline is marked. With them, every `manual` gate with one of
/// them after it, through `needs`: a person's release of it is the decision
/// to ship (in a governed Run these are its Environment approval gates). A
/// Fork Run approval gate never counts. Empty for a Run that is neither
/// governed nor a Deploy Run: nothing in it is a commit point.
pub fn commit_points(ir: &PipelineIr, governed: bool) -> Vec<String> {
    let steps: BTreeSet<&str> = ir
        .steps
        .iter()
        .filter(|s| {
            if governed {
                needs_environment_approval(ir, s)
            } else {
                !s.is_gate() && (s.deploy || ir.deploy)
            }
        })
        .map(|s| s.id.as_str())
        .collect();
    ir.steps
        .iter()
        .filter(|s| {
            steps.contains(s.id.as_str())
                || (is_manual_gate(s) && downstream(ir, &s.id).iter().any(|d| steps.contains(d)))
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

    /// Kills: a plan that started with its own cloud identity ends the time in
    /// which a newer Run may replace this one, so `replace-waiting` never
    /// replaces a Run that waits at `approve`.
    #[test]
    fn a_step_usable_before_approval_is_no_commit_point() {
        let mut ir = ir("environment: prod\nsteps:\n  - { id: plan, image: a, identities: [aws-plan] }\n  - { id: approve, gate: manual, needs: [plan] }\n  - { id: apply, image: a, needs: [approve], deploy: true }\n");
        assert_eq!(commit_points(&ir, true), ["plan", "approve", "apply"]);
        ir.steps[0].identities_before_approval = vec!["aws-plan".into()];
        assert_eq!(commit_points(&ir, true), ["approve", "apply"]);
    }

    #[test]
    fn an_ungoverned_run_counts_its_deploy_steps_and_the_gates_before_them() {
        let ir = ir("steps:\n  - { id: plan, image: a }\n  - { id: approve, gate: manual, needs: [plan] }\n  - { id: apply, image: a, needs: [approve], deploy: true }\n");
        assert_eq!(commit_points(&ir, false), ["approve", "apply"]);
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
