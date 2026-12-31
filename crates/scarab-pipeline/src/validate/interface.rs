//! Checking a library's interface and the `with:` values a caller passes it.

use crate::ir::PipelineIr;
use crate::params::{Interface, OutputSpec, ParamSpec, ParamType};
use crate::step::{exact_input_name, MatrixDimension, ReadyProbe, StepSpec};
use crate::validate::checks::own_templates;
use crate::validate::file_inputs::check_file_declarations;
use crate::validate::secret_inputs;
use crate::{cel, params};
use std::collections::{BTreeMap, BTreeSet};

/// Validate an invoke step against its library's reuse [`Interface`] (ADR-0038):
/// every required input present, no unknown extras, every exposed output naming a
/// real library step, and no sibling referencing an output the library does not
/// expose. Reports every problem it finds (does not short-circuit).
pub(crate) fn validate_interface(
    step: &StepSpec,
    key: &str,
    lib: &PipelineIr,
    siblings: &[StepSpec],
    diagnostics: &mut Vec<String>,
) {
    let iface = &lib.interface;

    // Declared param specs must be well-formed (env-safe names, sensible
    // required/default/choice, a parsable `validate:`) — ADR-0043 §2.
    params::validate_param_specs(&iface.inputs, &format!("library `{key}`"), diagnostics);
    // A library file input is declared as the Pipeline's is: the same path
    // rule, and no two of its own paths overlap (ADR 0096 §4).
    check_file_declarations(&iface.inputs, &format!("library `{key}`"), diagnostics);
    secret_inputs::check_library(lib, &format!("library `{key}`"), diagnostics);
    // A default is a plain value. Only the caller's `with:` holds a template
    // the compiler renders; a `${{` in a default would reach the Step as
    // text, which is never what its author meant.
    for p in &iface.inputs {
        if p.default
            .as_ref()
            .is_some_and(|d| d.to_string().contains("${{"))
        {
            diagnostics.push(format!(
                "library `{key}`: input `{}` has a default holding `${{{{ … }}}}`; a default \
                 is a plain value, and only the caller's `with:` may hold an expression",
                p.name
            ));
        }
    }

    // An input that reaches a Step with `forge_token`, `registry_auth`,
    // `identities` or a `security.sandbox` must be a value the library can check (ADR-0076 §2,
    // ADR-0018 amendment of 2026-11-12): a free string would let the caller
    // write into a Step that holds a credential or runs with seccomp off.
    for (name, lib_step, what) in guarded_input_reads(lib) {
        let Some(p) = iface.inputs.iter().find(|p| p.name == name) else {
            continue; // an undeclared input is reported where it is read
        };
        if p.r#type == ParamType::String && p.validate.is_none() {
            diagnostics.push(format!(
                "library `{key}`: input `{name}` reaches step `{lib_step}`, which has \
                 {what}; declare it as a `boolean`, a `number`, a `choice`, or a \
                 `string` with a `validate:` rule"
            ));
        }
    }

    check_with(
        step,
        &format!("library `{key}`"),
        &iface.inputs,
        diagnostics,
    );
    // Each exposed output must name a real library step.
    let lib_ids: BTreeSet<&str> = lib.steps.iter().map(|s| s.id.as_str()).collect();
    for out in &iface.outputs {
        let name = &out.name;
        // A library output is a Step's results: nothing checks a type on
        // it, so declaring one would promise what is not kept.
        if out.r#type != ParamType::String {
            diagnostics.push(format!(
                "step `{}`: library `{key}` declares output `{name}` as `{}`; a library \
                 output names a Step and is not typed (only a plugin gate's outputs are)",
                step.id,
                serde_json::to_value(out.r#type)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default()
            ));
        }
        if !lib_ids.contains(name.as_str()) {
            diagnostics.push(format!(
                "step `{}`: library `{key}` exposes output `{name}` but has no step `{name}`",
                step.id
            ));
        }
    }
    // Output references (ADR-0041): a sibling reads an exposed output as
    // `${{ outputs.<invoke-id>.<name> }}`. Validate each reference — undeclared
    // output, referencing without `needs`, or referencing a matrixed invoke
    // (ambiguous per-coordinate) — at compile.
    let exposed: BTreeSet<&str> = iface.outputs.iter().map(|o| o.name.as_str()).collect();
    let matrixed = step.matrix.is_some();
    for t in siblings {
        if t.id == step.id {
            continue;
        }
        for expr in own_templates(t).iter().flat_map(|w| w.exprs()) {
            let Ok(reads) = cel::reads(expr) else {
                continue;
            };
            let fields = reads
                .into_iter()
                .filter(|r| r.var == "outputs" && r.first.as_deref() == Some(step.id.as_str()))
                .filter_map(|r| r.second);
            for field in fields {
                if matrixed {
                    diagnostics.push(format!(
                        "step `{}`: references output `outputs.{}.{field}` of a matrixed invoke — per-coordinate output references are not supported (ADR-0041)",
                        t.id, step.id
                    ));
                } else if !exposed.contains(field.as_str()) {
                    diagnostics.push(format!(
                        "step `{}`: references undeclared output `outputs.{}.{field}` (library `{key}` exposes: [{}])",
                        t.id,
                        step.id,
                        iface.output_names().join(", ")
                    ));
                } else if !t.needs.0.contains(&step.id) {
                    // The value is only guaranteed to exist at launch if `t`
                    // depends on the invoke (ADR-0041 §4).
                    diagnostics.push(format!(
                        "step `{}`: reads `outputs.{}.{field}` but does not `needs: [{}]`",
                        t.id, step.id, step.id
                    ));
                }
            }
        }
    }
}

/// Check an invoke step's `with:` against the inputs its target declares
/// (`what` names the target in messages): every required input present, a
/// literal that converts to its type, and no unknown extras.
pub(crate) fn check_with(
    step: &StepSpec,
    what: &str,
    inputs: &[ParamSpec],
    diagnostics: &mut Vec<String>,
) {
    // Every required input must be supplied; a literal value must coerce to
    // the declared type (and be a valid choice / pass `validate:`); no unknown
    // extras. A template is converted and checked when a Step launches.
    // Optional inputs (a `default`) may be omitted — the default is bound.
    for p in inputs {
        match step.with.get(&p.name) {
            None => {
                if p.required {
                    diagnostics.push(format!(
                        "step `{}`: missing required input `{}` for {what}",
                        step.id, p.name
                    ));
                }
            }
            // A file input is bound to the caller's file input, and
            // checked where it is bound (`bind_file`).
            Some(_) if p.r#type == ParamType::File => {}
            Some(raw) if raw.contains("${{") => {}
            Some(raw) => {
                // `with:` values are authored as strings; coerce to the type.
                let supplied = serde_json::Value::String(raw.clone());
                if let Err(e) = params::resolve_one(p, &supplied) {
                    diagnostics.push(format!(
                        "step `{}`: input `{}` for {what}: {e}",
                        step.id, p.name
                    ));
                }
            }
        }
    }
    for k in step.with.keys() {
        if !inputs.iter().any(|p| &p.name == k) {
            diagnostics.push(format!(
                "step `{}`: unknown input `{k}` ({what} declares inputs: [{}])",
                step.id,
                inputs
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
}

/// What a Step holds that its inputs must be checked for: `forge_token`,
/// a `security.sandbox`, `registry_auth` or `identities` (whether or not the
/// org chose one, ADR 0099 §8), named as a message names it; `None` for a
/// Step with none of them.
fn guarded_by(step: &StepSpec) -> Option<&'static str> {
    if step.forge_token.is_some() {
        Some("`forge_token`")
    } else if step.sandbox().is_some() {
        Some("`security.sandbox`")
    } else if step.registry_auth.asks() {
        Some("`registry_auth`")
    } else if !step.identities.is_empty() {
        Some("`identities`")
    } else {
        None
    }
}

/// Each `(input, step, what)` where a library Step with `forge_token`, a
/// sandbox, `registry_auth` or `identities` ([`guarded_by`], named by `what`) reads
/// `inputs.<input>` in its image, command or env, or takes a matrix
/// dimension's values from it, once per pair. A read of `inputs` whole
/// counts as a read of every input.
fn guarded_input_reads(lib: &PipelineIr) -> BTreeSet<(String, String, &'static str)> {
    let mut out = BTreeSet::new();
    for step in &lib.steps {
        let Some(what) = guarded_by(step) else {
            continue;
        };
        // A matrix dimension's values from an input are the Step's
        // `matrix`, which its templates read.
        for dim in step.matrix.iter().flat_map(|m| m.dimensions.values()) {
            if let Some(name) = match dim {
                MatrixDimension::Input(text) => exact_input_name(text),
                MatrixDimension::Values(_) => None,
            } {
                out.insert((name, step.id.clone(), what));
            }
        }
        let mut texts: Vec<&str> = vec![step.image.as_str()];
        texts.extend(step.command.iter().map(String::as_str));
        texts.extend(step.env.iter().map(|(_, v)| v.as_str()));
        for text in texts {
            for i in cel::scan_interpolations(text).0 {
                let Ok(reads) = cel::reads(text[i.inner].trim()) else {
                    continue;
                };
                for r in reads.into_iter().filter(|r| r.var == "inputs") {
                    match r.first {
                        Some(name) => {
                            out.insert((name, step.id.clone(), what));
                        }
                        None => {
                            for p in &lib.interface.inputs {
                                out.insert((p.name.clone(), step.id.clone(), what));
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// Is `s` an RFC-1123 DNS label (lowercase alnum + interior `-`, ≤63 chars)? A
/// shared service's name is the hostname Steps reach it by (ADR-0058), so it
/// must be a valid label.
pub(crate) fn is_dns_label(s: &str) -> bool {
    if s.is_empty() || s.len() > 63 {
        return false;
    }
    let bytes = s.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Validate a service `ready:` probe (ADR-0058), shared by the per-Step sidecar
/// and pipeline-level shared-service paths. `ctx` is the diagnostic prefix (e.g.
/// `` step `test` `` or `` service `db` ``). Absent probe = nothing to check.
pub(crate) fn validate_ready_probe(
    ready: &Option<ReadyProbe>,
    ctx: &str,
    diagnostics: &mut Vec<String>,
) {
    let Some(ready) = ready else { return };
    // Exactly one of tcp/exec/http (a probe with none set is meaningless; more
    // than one is ambiguous).
    if ready.forms_set() != 1 {
        diagnostics.push(format!(
            "{ctx}: a service `ready` probe must set exactly one of `tcp`/`exec`/`http`"
        ));
    }
    if ready.tcp == Some(0) {
        diagnostics.push(format!(
            "{ctx}: a service `ready.tcp` port must be greater than zero"
        ));
    }
    if ready.http.as_ref().is_some_and(|h| h.port == 0) {
        diagnostics.push(format!(
            "{ctx}: a service `ready.http.port` must be greater than zero"
        ));
    }
}

/// The characters a matrix value taken from an input may not hold: each
/// would break the Step's id (`<step>[<dim>=<value>]`) or a coordinate key
/// of `placement_profiles`. A `/` is allowed (`linux/amd64`).
pub(crate) const MATRIX_INPUT_VALUE_FORBIDDEN: [char; 4] = ['[', ']', ',', '='];

// --- a plugin gate's interface and what its plugin returns (ADR-0076 §7) --

/// The most bytes of output one plugin gate release may carry, as JSON: the
/// cap on a Step's results (ADR-0041).
pub const MAX_GATE_OUTPUT_BYTES: usize = 64 * 1024;

/// Check a plugin's outputs against what its gate declares (ADR-0076 §7):
/// exactly the declared names, each of its declared type (`string`,
/// `boolean` or `number`; nothing is converted), at most
/// [`MAX_GATE_OUTPUT_BYTES`] in all. What is returned is stored as the
/// gate's results; a downstream Step reads it as `${{ outputs.<gate>.<name>
/// }}`, a value from outside the Pipeline
/// ([`ValueSource::Outside`](crate::ValueSource::Outside)).
pub fn check_gate_outputs(
    declared: &[OutputSpec],
    got: &serde_json::Map<String, serde_json::Value>,
) -> Result<BTreeMap<String, serde_json::Value>, String> {
    let size = serde_json::to_vec(got)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if size > MAX_GATE_OUTPUT_BYTES {
        return Err(format!(
            "the outputs are {size} bytes; at most {MAX_GATE_OUTPUT_BYTES} are kept"
        ));
    }
    // Postgres `jsonb` cannot hold U+0000; refuse it here as a bad output
    // rather than fail the write.
    if let Some(k) = got.keys().find(|k| k.contains('\0')) {
        return Err(format!(
            "output name `{}` contains a NUL character",
            k.escape_debug()
        ));
    }
    let names = || {
        declared
            .iter()
            .map(|o| o.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Some(extra) = got.keys().find(|k| !declared.iter().any(|o| &o.name == *k)) {
        return Err(format!(
            "output `{}` is not one the gate declares (it declares: [{}])",
            extra.escape_debug(),
            names()
        ));
    }
    let mut out = BTreeMap::new();
    for o in declared {
        let Some(v) = got.get(&o.name) else {
            return Err(format!(
                "output `{}` is missing; a release returns every output the gate declares \
                 ([{}])",
                o.name,
                names()
            ));
        };
        let ok = match o.r#type {
            ParamType::String => v.is_string(),
            ParamType::Boolean => v.is_boolean(),
            ParamType::Number => v.is_number(),
            ParamType::Choice | ParamType::File | ParamType::Secret => false,
        };
        if !ok {
            return Err(format!(
                "output `{}` must be a {}, got `{}`",
                o.name,
                param_type_name(o.r#type),
                json_kind(v)
            ));
        }
        if v.as_str().is_some_and(|s| s.contains('\0')) {
            return Err(format!("output `{}` contains a NUL character", o.name));
        }
        out.insert(o.name.clone(), v.clone());
    }
    Ok(out)
}

/// The wire name of a [`ParamType`].
fn param_type_name(t: ParamType) -> &'static str {
    match t {
        ParamType::String => "string",
        ParamType::Boolean => "boolean",
        ParamType::Number => "number",
        ParamType::Choice => "choice",
        ParamType::File => "file",
        ParamType::Secret => "secret",
    }
}

/// The JSON kind of `v`, for a message.
fn json_kind(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Check a plugin gate's declared [`Interface`] (ADR-0076 §7): its inputs as
/// any launch parameter's ([`params::validate_param_specs`]); its outputs
/// named as a result is (`[A-Za-z0-9_-]`, 1-64), distinct, and of a type
/// a release can be checked against (`string`, `boolean`, `number`).
/// Each problem is pushed onto `diagnostics`, prefixed with `what`.
pub fn validate_gate_interface(iface: &Interface, what: &str, diagnostics: &mut Vec<String>) {
    params::validate_param_specs(&iface.inputs, what, diagnostics);
    for p in iface.inputs.iter().filter(|p| p.r#type == ParamType::File) {
        diagnostics.push(format!(
            "{what}: input `{}` is `type: file`; a plugin gate takes no file",
            p.name
        ));
    }
    for p in iface
        .inputs
        .iter()
        .filter(|p| p.r#type == ParamType::Secret)
    {
        diagnostics.push(format!(
            "{what}: input `{}` is `type: secret`; a plugin gate takes no secret",
            p.name
        ));
    }
    for p in &iface.inputs {
        if p.default
            .as_ref()
            .is_some_and(|d| d.to_string().contains("${{"))
        {
            diagnostics.push(format!(
                "{what}: input `{}` has a default holding `${{{{ … }}}}`; a default is a plain \
                 value",
                p.name
            ));
        }
    }
    let mut seen = BTreeSet::new();
    for o in &iface.outputs {
        let name_ok = !o.name.is_empty()
            && o.name.len() <= 64
            && o.name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !name_ok {
            diagnostics.push(format!(
                "{what}: output `{}` must be 1-64 of `A-Z`, `a-z`, `0-9`, `_`, `-`",
                o.name.escape_debug()
            ));
        }
        if !seen.insert(o.name.as_str()) {
            diagnostics.push(format!("{what}: output `{}` is declared twice", o.name));
        }
        if matches!(
            o.r#type,
            ParamType::Choice | ParamType::File | ParamType::Secret
        ) {
            diagnostics.push(format!(
                "{what}: output `{}` is a `{}`; an output is a `string`, `boolean` or \
                 `number`",
                o.name,
                param_type_name(o.r#type)
            ));
        }
    }
}
