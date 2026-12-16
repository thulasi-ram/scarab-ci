//! Which `event` fields a compiled Pipeline's templates read (ADR-0076 §9),
//! and the reads a template may not make: passes over the compiled IR, its
//! Steps and the scopes they render in, on top of the field rules in
//! [`crate::event`].

use std::collections::BTreeSet;

use crate::event::template_reads;
use crate::scope::{BoundValue, ScopeInputs};
use crate::{GuardedOff, PipelineIr};

/// Every template of a compiled Step: its image, command and env values, and
/// the `with:` templates of each scope it renders in. Each with the name the
/// compiler reports it by.
fn step_templates(step: &crate::StepSpec) -> Vec<(String, &str)> {
    let mut out = vec![("image".to_string(), step.image.as_str())];
    out.extend(
        step.command
            .iter()
            .enumerate()
            .map(|(i, c)| (format!("command[{i}]"), c.as_str())),
    );
    out.extend(
        step.env
            .iter()
            .enumerate()
            .map(|(i, (_, v))| (format!("env[{i}][1]"), v.as_str())),
    );
    if let Some(scope) = &step.scope {
        for s in scope.chain() {
            if let ScopeInputs::Bound(bindings) = &s.inputs {
                for (name, b) in bindings {
                    if let BoundValue::Template(t) = &b.value {
                        out.push((format!("with.{name}"), t.as_str()));
                    }
                }
            }
        }
    }
    out
}

/// The `event` fields a Run of `ir` reads, which Run creation checks
/// ([`facts`](crate::event::facts)): the templates of each Step that is not
/// in `guarded_off`, and the `concurrency.group`. A guarded-off Step never
/// runs in the Run, so its templates never render (ADR 0093). The
/// concurrency group is not a Step: it renders for every Run.
pub fn reads(ir: &PipelineIr, guarded_off: &GuardedOff) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for step in ir.steps.iter().filter(|s| !guarded_off.contains(&s.id)) {
        for (_, text) in step_templates(step) {
            out.extend(template_reads(text).0);
        }
    }
    if let Some(c) = &ir.concurrency {
        out.extend(template_reads(&c.group).0);
    }
    out
}

/// Each template of `ir` that reads `event` in a way a template may not. A
/// `concurrency.group` is a template too: Run creation renders it against
/// the same checked values.
pub(crate) fn check(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    if let Some(c) = &ir.concurrency {
        let mut seen = BTreeSet::new();
        for e in template_reads(&c.group).1 {
            let d = format!("concurrency: group {e}");
            if seen.insert(d.clone()) {
                diagnostics.push(d);
            }
        }
    }
    for step in &ir.steps {
        let mut seen = BTreeSet::new();
        for (field, text) in step_templates(step) {
            for e in template_reads(text).1 {
                let d = format!("step `{}`: `{field}` {e}", step.id);
                if seen.insert(d.clone()) {
                    diagnostics.push(d);
                }
            }
        }
    }
}
