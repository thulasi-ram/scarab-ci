//! A gate's `approve_when` (ADR-0091 §2): a CEL condition decided once when
//! a `manual` gate is reached.
//!
//! Its reads are checked with the gate's templates (`own_templates`), by the
//! rules a template follows: an `outputs.<id>.<name>` names a Step the gate
//! needs and a result that Step declares, a `run.steps.<id>.status` names a
//! Step upstream of the gate, and in a library both name that library's own
//! Steps. This module adds what is particular to the condition: the kind it
//! is written on, that it parses within the expression limits, and that it
//! reads neither `secrets` nor `env`. That each Step whose `outputs` it reads
//! declares `results:` is checked with the other reads of Results
//! (`validate_declared_reads`).

use crate::cel::{self, Read};
use crate::ir::PipelineIr;
use crate::step::StepSpec;
use std::collections::BTreeSet;

/// The condition of a `manual` gate Step. `None` for any other Step: on
/// another kind the condition is refused, not read.
pub(crate) fn condition_of(step: &StepSpec) -> Option<&str> {
    let gate = step.gate.as_ref()?;
    match gate.kind() {
        Some("manual") => gate.approve_when.as_deref(),
        _ => None,
    }
}

/// Every `gate.approve_when` is on a `manual` gate, parses within the
/// expression limits, and reads neither `secrets` nor `env`: its values are
/// written in the Run's record, and the gate is decided by the scheduler,
/// which has neither. A matrix's copies of one gate are reported once.
pub(crate) fn validate_approve_when(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut push = |d: String, diagnostics: &mut Vec<String>| {
        if seen.insert(d.clone()) {
            diagnostics.push(d);
        }
    };
    for step in &ir.steps {
        let Some(gate) = &step.gate else { continue };
        let Some(expr) = gate.approve_when.as_deref() else {
            continue;
        };
        let id = step.id.split('[').next().unwrap_or(&step.id);
        let at = format!("step `{id}`: `gate.approve_when`");
        match gate.kind() {
            Some("manual") => {}
            Some("plugin") => {
                push(
                    format!(
                        "{at} is allowed only on a `manual` gate; a plugin gate is released by \
                         its plugin"
                    ),
                    diagnostics,
                );
                continue;
            }
            kind => {
                push(
                    format!(
                        "{at} is allowed only on a `manual` gate, not on a `{}` gate",
                        kind.unwrap_or_default()
                    ),
                    diagnostics,
                );
                continue;
            }
        }
        for d in condition_problems(&at, expr).err().unwrap_or_default() {
            push(d, diagnostics);
        }
    }
}

/// What is wrong with a condition decided when its Step is reached (a
/// gate's `approve_when`, a Step's `skip_when`), each message beginning with
/// `at`: it is empty, does not parse within the expression limits, or reads
/// `secrets` or `env`, which the scheduler that decides it does not have and
/// which would be kept in the Run's record with the values it read. Its
/// reads when nothing is wrong.
pub(crate) fn condition_problems(at: &str, expr: &str) -> Result<Vec<Read>, Vec<String>> {
    if expr.trim().is_empty() {
        return Err(vec![format!("{at} is empty")]);
    }
    let reads = cel::check_condition(expr)
        .and_then(|()| cel::reads(expr))
        .map_err(|e| vec![format!("{at}: {e}")])?;
    let problems: Vec<String> = ["secrets", "env"]
        .into_iter()
        .filter(|var| reads.iter().any(|r| r.var == *var))
        .map(|var| {
            format!(
                "{at} reads `{var}`; a condition reads `outputs`, `run`, `event`, `inputs` and \
                 `matrix`, and the values it reads are kept in the Run's record"
            )
        })
        .collect();
    match problems.is_empty() {
        true => Ok(reads),
        false => Err(problems),
    }
}
