//! A Step's `skip_when` (ADR-0094): a CEL condition decided once when the
//! Step is reached; true skips it.
//!
//! Its reads are checked with the Step's templates (`own_templates`), as a
//! gate's `approve_when` is: an `outputs.<id>.<name>` names a Step it needs
//! and a result that Step declares, a `run.steps.<id>.status` names a Step
//! upstream of it, and in a library both name that library's own Steps.
//! Where it may be written is checked as the Pipeline compiles: a library
//! `invoke:` refuses it, and so does a matrix Step that another Step needs.
//! This module adds what is particular to the condition: it parses within
//! the expression limits, reads neither `secrets` nor `env`, and reads
//! something only known when the Step is reached.

use crate::ir::PipelineIr;
use crate::validate::approve_when::condition_problems;
use std::collections::BTreeSet;

/// Every `skip_when` parses within the expression limits, reads neither
/// `secrets` nor `env`, and reads `outputs` or `run.steps`: a condition that reads
/// neither has the same value at Run creation, where `when:` decides it. A
/// matrix's copies of one Step are reported once.
pub(crate) fn validate_skip_when(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for step in &ir.steps {
        let Some(expr) = step.skip_when.as_deref() else {
            continue;
        };
        let id = step.id.split('[').next().unwrap_or(&step.id);
        let at = format!("step `{id}`: `skip_when`");
        let problems = match condition_problems(&at, expr) {
            Ok(reads)
                if reads.iter().any(|r| {
                    r.var == "outputs" || (r.var == "run" && r.first.as_deref() == Some("steps"))
                }) =>
            {
                continue
            }
            Ok(_) => vec![format!(
                "{at} reads neither `outputs` nor `run.steps`, so it has the same value when the \
                 Run is created; write it as `when:`, which is decided then"
            )],
            Err(problems) => problems,
        };
        for d in problems {
            if seen.insert(d.clone()) {
                diagnostics.push(d);
            }
        }
    }
}
