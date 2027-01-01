//! Secret inputs at compile (ADR 0108, ADR 0109): a Step's `{ input: … }`
//! entries, a secret handed to a library or a plugin gate, and the refusal of
//! every expression that reads one.

use std::collections::BTreeSet;

use serde::Deserialize;

use crate::cel;
use crate::compile::bind::{declared_input, Level};
use crate::ir::PipelineIr;
use crate::params::ParamSpec;
use crate::scope::{Binding, BoundValue, ScopeInputs};
use crate::step::{exact_input_name, SecretInputRef, StepSpec};

/// One diagnostic for each input of `source`, a file as written, declared
/// with the `type: secret` of Scarab 0.35.
pub(super) fn old_declarations(source: &str) -> Vec<String> {
    #[derive(Deserialize)]
    struct File {
        #[serde(default)]
        interface: Interface,
    }
    #[derive(Deserialize, Default)]
    struct Interface {
        #[serde(default)]
        inputs: Vec<serde_json::Value>,
    }
    let Ok(file) = scarab_yaml::from_str::<File>(source) else {
        return Vec::new();
    };
    let inputs = file.interface.inputs.iter();
    inputs
        .filter(|p| p.get("type").and_then(|t| t.as_str()) == Some("secret"))
        .map(|p| {
            let name = p.get("name").and_then(|n| n.as_str()).unwrap_or_default();
            format!(
                "interface: input `{name}` is `type: secret`, which is now `type: string, secret: \
                 true`; a `file` or a `number` can be secret too"
            )
        })
        .collect()
}

/// Move the `{ input: … }` entries of the `secrets` of `step`, written at
/// `level`, to its `secret_inputs`, each naming the Run's secret input. A
/// library's Step names an input of its library, which the callers bound.
pub(super) fn split_off(step: &mut StepSpec, level: &Level<'_>, diagnostics: &mut Vec<String>) {
    let secrets = std::mem::take(&mut step.secrets);
    for s in secrets {
        let Some(named) = s.input else {
            step.secrets.push(s);
            continue;
        };
        let input = match level.library {
            // Checked with the Pipeline's own interface (validate/secret_inputs.rs).
            None => named,
            Some((label, _)) => match run_input(&named, level) {
                Some(input) => input,
                None => {
                    // One that is declared has no value because of its
                    // caller's `with:`, which was reported.
                    if !declared_input(&named, level).is_some_and(|p| p.secret) {
                        diagnostics.push(format!(
                            "library `{label}`, step `{}`: `secrets:` names input `{named}`, \
                             which is not a secret input of the library",
                            step.id
                        ));
                    }
                    continue;
                }
            },
        };
        step.secret_inputs.push(SecretInputRef {
            input,
            name: s.name,
            env: s.env,
        });
    }
}

/// The Run's secret input that the secret input `name` of the library at
/// `level` is bound to.
fn run_input(name: &str, level: &Level<'_>) -> Option<String> {
    let ScopeInputs::Bound(bindings) = &level.scope.inputs else {
        return None;
    };
    match &bindings.get(name)?.value {
        BoundValue::Secret(input) => Some(input.clone()),
        _ => None,
    }
}

/// Bind `p`, an input of `what`, to what a caller at `level` wrote for it,
/// `raw`, when either side is a secret: a secret goes only into a secret
/// input, and a secret input takes only a secret, of its own type and format.
/// `None` when neither is. `Some(Ok(None))` when the caller's own is not
/// bound, which was reported. A refusal does not quote `raw`: a person may
/// have written the secret there.
pub(super) fn bind(
    p: &ParamSpec,
    what: &str,
    raw: &str,
    level: &Level<'_>,
) -> Option<Result<Option<Binding>, String>> {
    let read = exact_input_name(raw);
    let given = read.as_deref().and_then(|x| declared_input(x, level));
    let given_secret = given.filter(|c| c.secret);
    if !p.secret {
        let c = given_secret?;
        return Some(Err(format!(
            "`inputs.{}` is a secret input, and input `{}` of {what} is not: its value would be \
             shown on the Run; it must declare `secret: true`",
            c.name, p.name
        )));
    }
    Some(match (read.as_deref(), given_secret) {
        (None, _) => Err(format!(
            "`{}` is a secret input; bind it to one of your secret inputs as \
             `${{{{ inputs.<name> }}}}` and nothing else",
            p.name
        )),
        (Some(x), None) => Err(match given {
            Some(_) => format!(
                "`inputs.{x}` is not a secret input, and input `{}` of {what} is; declare `{x}` \
                 with `secret: true`",
                p.name
            ),
            None => format!("`inputs.{x}` is not a declared input"),
        }),
        (Some(x), Some(c)) if c.r#type != p.r#type => Err(format!(
            "`inputs.{x}` is a secret `{}`, and input `{}` of {what} takes a secret `{}`",
            c.r#type.as_str(),
            p.name,
            p.r#type.as_str()
        )),
        (Some(x), Some(c)) if p.format.is_some() && c.format != p.format => Err(format!(
            "input `{}` of {what} has a `format:` that `inputs.{x}` does not declare; its value \
             would not be checked before the Run starts",
            p.name
        )),
        (Some(x), Some(_)) => Ok(match level.library {
            None => Some(Binding::secret(x)),
            Some(_) => run_input(x, level).map(Binding::secret),
        }),
    })
}

/// The keys whose text is one expression, with no `${{ }}` around it.
const EXPRESSION_KEYS: [&str; 3] = ["when", "skip_when", "approve_when"];

/// One diagnostic for each secret input an expression of `authored`, a
/// Pipeline or a library file, reads in a Step, a trigger or the concurrency
/// key. The value is in none of them at launch either. An invoke Step's
/// `with:` value that is exactly one input names it and is not an expression
/// that reads it: [`bind`] checks it.
pub(super) fn reads(authored: &PipelineIr) -> Vec<String> {
    let secrets: BTreeSet<&str> = authored
        .interface
        .inputs
        .iter()
        .filter(|p| p.secret)
        .map(|p| p.name.as_str())
        .collect();
    if secrets.is_empty() {
        return Vec::new();
    }
    let mut places = vec![
        ("concurrency".to_string(), to_value(&authored.concurrency)),
        ("triggers".to_string(), to_value(&authored.triggers)),
    ];
    places.extend(authored.steps.iter().map(|s| {
        (
            format!("step `{}`", s.id),
            to_value(without_names(s).as_ref()),
        )
    }));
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

/// `step` without the `with:` values that are exactly one input.
fn without_names(step: &StepSpec) -> std::borrow::Cow<'_, StepSpec> {
    if !step.is_invoke() {
        return std::borrow::Cow::Borrowed(step);
    }
    let mut step = step.clone();
    step.with.retain(|_, raw| exact_input_name(raw).is_none());
    std::borrow::Cow::Owned(step)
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
