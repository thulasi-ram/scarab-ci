//! Checking `type: secret` inputs and `format:` (ADR 0108): each one's own
//! declaration, the triggers that may start a Pipeline that has one, and the
//! Steps that name one.

use crate::ir::PipelineIr;
use crate::params::{ParamSpec, ParamType, MAX_SECRET_INPUTS};
use crate::validate::file_inputs::ASKING_TRIGGERS;

/// Push a diagnostic for each problem with the Pipeline's secret inputs.
pub(crate) fn validate_secret_inputs(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    let inputs = &ir.interface.inputs;
    check_formats(inputs, "interface", diagnostics);
    let secrets: Vec<&ParamSpec> = inputs
        .iter()
        .filter(|p| p.r#type == ParamType::Secret)
        .collect();
    for p in &secrets {
        if !p.required || p.default.is_some() {
            diagnostics.push(format!(
                "interface: secret input `{}` must be required and cannot have a `default`: a \
                 person types it for each Run",
                p.name
            ));
        }
        if p.options.is_some() || p.validate.is_some() {
            diagnostics.push(format!(
                "interface: secret input `{}` cannot have `options`/`validate`",
                p.name
            ));
        }
    }
    if secrets.len() > MAX_SECRET_INPUTS {
        diagnostics.push(format!(
            "interface: {} secret inputs, more than the {MAX_SECRET_INPUTS} a Pipeline may declare",
            secrets.len()
        ));
    }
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
                Some(p) if p.r#type == ParamType::Secret => {}
                Some(p) => diagnostics.push(format!(
                    "step `{}`: `secrets:` names input `{}`, which is a `{}` input, not a secret",
                    step.id,
                    s.input,
                    p.r#type.as_str()
                )),
                None => diagnostics.push(format!(
                    "step `{}`: `secrets:` names input `{}`, which the pipeline does not declare",
                    step.id, s.input
                )),
            }
        }
    }
}

/// `format:` is for text: a `string` or a `secret`.
fn check_formats(inputs: &[ParamSpec], what: &str, diagnostics: &mut Vec<String>) {
    for p in inputs {
        if p.format.is_some() && !matches!(p.r#type, ParamType::String | ParamType::Secret) {
            diagnostics.push(format!(
                "{what}: parameter `{}` declares `format:`, which only a `string` or a `secret` \
                 input takes",
                p.name
            ));
        }
    }
}

/// The checks on a library's interface and its Steps: a library declares no
/// secret input, so none of its Steps can name one.
pub(crate) fn check_library(lib: &PipelineIr, what: &str, diagnostics: &mut Vec<String>) {
    check_formats(&lib.interface.inputs, what, diagnostics);
    for p in &lib.interface.inputs {
        if p.r#type == ParamType::Secret {
            diagnostics.push(format!(
                "{what}: input `{}` is `type: secret`, which a library cannot declare; write the \
                 step that needs it in the Pipeline file",
                p.name
            ));
        }
    }
    for step in &lib.steps {
        for s in step.secrets.iter().filter_map(|s| s.input.as_deref()) {
            diagnostics.push(format!(
                "{what}: step `{}` names the secret input `{s}`; only a step in the Pipeline file \
                 can",
                step.id
            ));
        }
    }
}
