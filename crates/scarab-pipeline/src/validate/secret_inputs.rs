//! Checking secret inputs (ADR 0109) and `format:` (ADR 0108): each one's own
//! declaration, the triggers that may start a Pipeline that has one, and the
//! Steps that name one.

use crate::ir::PipelineIr;
use crate::params::{ParamSpec, ParamType, MAX_SECRET_INPUTS};
use crate::step::SECRETS_DIR;
use crate::validate::file_inputs::ASKING_TRIGGERS;

/// Push a diagnostic for each problem with the Pipeline's secret inputs.
pub(crate) fn validate_secret_inputs(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    let inputs = &ir.interface.inputs;
    check_secret_declarations(inputs, "interface", diagnostics);
    let secrets: Vec<&ParamSpec> = inputs.iter().filter(|p| p.secret).collect();
    if let Some(first) = secrets.first() {
        for kind in ir.triggers.0.keys() {
            if !ASKING_TRIGGERS.contains(&kind.as_str()) {
                diagnostics.push(format!(
                    "trigger `{kind}`: a pipeline with a secret input (`{}`) may only start on \
                     `manual` or `api`",
                    first.name
                ));
            }
        }
    }
    for step in &ir.steps {
        for s in &step.secret_inputs {
            match inputs.iter().find(|p| p.name == s.input) {
                Some(p) if p.secret && p.r#type == ParamType::File && s.env => {
                    diagnostics.push(format!(
                        "step `{}`: secret input `{}` is a file, which cannot be an environment \
                         variable; remove `env: true` and read {SECRETS_DIR}/{}",
                        step.id, s.input, s.name
                    ))
                }
                Some(p) if p.secret => {}
                Some(_) => diagnostics.push(format!(
                    "step `{}`: `secrets:` names input `{}`, which is not secret; declare it with \
                     `secret: true`",
                    step.id, s.input
                )),
                None => diagnostics.push(format!(
                    "step `{}`: `secrets:` names input `{}`, which the pipeline does not declare",
                    step.id, s.input
                )),
            }
        }
    }
}

/// The checks on the secret inputs and the `format:` among `inputs`, declared
/// by `what` (`interface` for the Pipeline, a library or a plugin gate).
pub(crate) fn check_secret_declarations(
    inputs: &[ParamSpec],
    what: &str,
    diagnostics: &mut Vec<String>,
) {
    let secrets = inputs.iter().filter(|p| p.secret).count();
    if secrets > MAX_SECRET_INPUTS {
        diagnostics.push(format!(
            "{what}: {secrets} secret inputs, more than the {MAX_SECRET_INPUTS} one may declare"
        ));
    }
    for p in inputs {
        let name = &p.name;
        if p.format.is_some() && p.r#type != ParamType::String {
            diagnostics.push(format!(
                "{what}: parameter `{name}` declares `format:`, which only a `string` input takes"
            ));
        }
        if !p.secret {
            continue;
        }
        if matches!(p.r#type, ParamType::Boolean | ParamType::Choice) {
            diagnostics.push(format!(
                "{what}: input `{name}` is a `{}`, which cannot be secret: everyone who reads the \
                 file knows its values; `secret: true` is for a `string`, a `number` or a `file`",
                p.r#type.as_str()
            ));
        }
        if !p.required || p.default.is_some() {
            diagnostics.push(format!(
                "{what}: secret input `{name}` must be required and cannot have a `default`: a \
                 person gives it for each Run"
            ));
        }
        if p.options.is_some() || p.validate.is_some() {
            diagnostics.push(format!(
                "{what}: secret input `{name}` cannot have `options`/`validate`"
            ));
        }
        if p.path.is_some() || p.max_size.is_some() {
            diagnostics.push(format!(
                "{what}: secret input `{name}` cannot have `path`/`max_size`: it is not placed in \
                 the Workspace; a step that names it in `secrets:` reads {SECRETS_DIR}/<name>"
            ));
        }
    }
}
