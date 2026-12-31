//! Secret inputs at compile (ADR 0108): a Step's `{ input: … }` entries, and
//! the refusal of every expression that reads one.

use std::collections::BTreeSet;

use crate::cel;
use crate::ir::PipelineIr;
use crate::params::{ParamSpec, ParamType};
use crate::step::{SecretInputRef, StepSpec};

/// Whether `p` is an input a server before
/// [`IR_VERSION_SECRET_INPUTS`](crate::IR_VERSION_SECRET_INPUTS) cannot decode.
pub(super) fn is_new(p: &ParamSpec) -> bool {
    p.r#type == ParamType::Secret || p.format.is_some()
}

/// Move the `{ input: … }` entries of `step`'s `secrets` to its
/// `secret_inputs`.
pub(super) fn split_off(step: &mut StepSpec) {
    let secrets = std::mem::take(&mut step.secrets);
    for s in secrets {
        match s.input {
            None => step.secrets.push(s),
            Some(input) => step.secret_inputs.push(SecretInputRef {
                input,
                name: s.name,
                env: s.env,
            }),
        }
    }
}

/// The keys whose text is one expression, with no `${{ }}` around it.
const EXPRESSION_KEYS: [&str; 3] = ["when", "skip_when", "approve_when"];

/// One diagnostic for each secret input an expression of the Pipeline file
/// reads, in a Step (a library's `with:` among it), a trigger or the
/// concurrency key. The value is in none of them at launch either.
pub(super) fn reads(authored: &PipelineIr) -> Vec<String> {
    let secrets: BTreeSet<&str> = authored
        .interface
        .inputs
        .iter()
        .filter(|p| p.r#type == ParamType::Secret)
        .map(|p| p.name.as_str())
        .collect();
    if secrets.is_empty() {
        return Vec::new();
    }
    let mut places = vec![
        ("concurrency".to_string(), to_value(&authored.concurrency)),
        ("triggers".to_string(), to_value(&authored.triggers)),
    ];
    places.extend(
        authored
            .steps
            .iter()
            .map(|s| (format!("step `{}`", s.id), to_value(s))),
    );
    let mut out = Vec::new();
    for (place, value) in &places {
        let mut read = BTreeSet::new();
        collect(value, false, &mut read);
        out.extend(
            read.iter()
                .filter(|n| secrets.contains(n.as_str()))
                .map(|n| {
                    format!(
                "{place}: reads `inputs.{n}`, a secret input; its value is never part of an \
                 expression, so name it in a step's `secrets:` as `{{ input: {n} }}` and read \
                 the file"
            )
                }),
        );
    }
    out
}

fn to_value(part: &impl serde::Serialize) -> serde_json::Value {
    serde_json::to_value(part).unwrap_or_default()
}

/// The inputs read by name in the expressions of `v`. `whole` when `v` is the
/// value of one of [`EXPRESSION_KEYS`].
fn collect(v: &serde_json::Value, whole: bool, out: &mut BTreeSet<String>) {
    let mut add = |expr: &str| {
        out.extend(
            cel::reads(expr.trim())
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.var == "inputs")
                .filter_map(|r| r.first),
        )
    };
    match v {
        serde_json::Value::String(text) => {
            if whole {
                add(text);
            }
            for i in cel::scan_interpolations(text).0 {
                add(&text[i.inner]);
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|x| collect(x, whole, out)),
        serde_json::Value::Object(fields) => fields
            .iter()
            .for_each(|(k, x)| collect(x, EXPRESSION_KEYS.contains(&k.as_str()), out)),
        _ => {}
    }
}
