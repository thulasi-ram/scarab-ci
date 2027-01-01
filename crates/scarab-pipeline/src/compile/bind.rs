//! Binding a library to its caller: `with:` values, the scope its templates
//! read, its outputs, plugin gates, and placement maps.

use super::LibsRef;
use crate::compile::library::{invoke_of, is_own_node, InvokeTarget, ReadInvoke};
use crate::compile::limits::{MAX_COMPILED_STEPS, MAX_INLINE_DIAGNOSTICS, MAX_SOURCE_BYTES};
use crate::compile::secret_inputs;
use crate::ir::PipelineIr;
use crate::params::{ParamSpec, ParamType};
use crate::scope::{status_read, Binding, BoundValue, Guard, OutputSource, Scope, ScopeInputs};
use crate::step::Gate;
use crate::step::{
    exact_input_name, is_connection_name, ConnectionChoice, CoordinatePlacement, MatrixDimension,
    OriginEntry, OriginKind, PlacementProfiles, PluginGateDef, PluginGateSpec, SecretInputRef,
    StepSpec, When,
};
use crate::validate::checks::own_templates;
use crate::validate::interface::check_with;
use crate::validate::status_reads::{invoke_status_read, reads_run};
use crate::{cel, params};
use std::collections::{BTreeMap, BTreeSet};

/// The gate nodes `invoke: plugin:<installation>/<gate>` inlines (ADR-0076
/// §7): one `gate: plugin` node with the invoke step's id, or one per
/// coordinate of its `matrix`. Its releaser is the installation; its inputs
/// are bound from `with:` like a library's ([`bind_with`]) and render in
/// the invoke step's scope when the gate is reached; its `gate.expires_after`
/// is required, since a gate otherwise waits forever.
#[allow(clippy::too_many_arguments)]
pub(super) fn plugin_gate_nodes(
    step: &StepSpec,
    target: &str,
    def: &PluginGateDef,
    level: &Level<'_>,
    siblings: &[StepSpec],
    exposed: &BTreeMap<String, Option<Vec<String>>>,
    libs: &LibsRef<'_>,
    diagnostics: &mut Vec<String>,
) -> Vec<StepSpec> {
    let (installation, gate) = target.split_once('/').unwrap_or((target, ""));
    let what = format!("plugin gate `plugin:{target}`");
    if step.gate_expires_after().is_none() {
        diagnostics.push(format!(
            "step `{}`: a plugin gate must set `gate.expires_after` (seconds): nothing else \
             ends the wait when the plugin does not answer",
            step.id
        ));
    }
    // What an invoke step carries applies to the Steps it inlines; a plugin
    // gate is a gate, and a gate runs nothing.
    for (field, set) in [
        ("timeout", step.timeout.is_some()),
        ("resources", step.resources.is_declared()),
        ("placement_profiles", !step.placement_profiles.is_empty()),
        ("deploy", step.deploy),
    ] {
        if set {
            diagnostics.push(format!(
                "step `{}`: `{field}` cannot be set on a plugin gate, which runs nothing",
                step.id
            ));
        }
    }
    let connections = plugin_connections(step, installation, def, level, diagnostics);
    let before = diagnostics.len();
    params::validate_param_specs(&def.interface.inputs, &what, diagnostics);
    check_with(step, &what, &def.interface.inputs, diagnostics);
    // A plugin gate takes no file (`validate_gate_interface` says so), so a
    // file input of its interface is not bound, and not reported twice.
    let bindable: Vec<ParamSpec> = def
        .interface
        .inputs
        .iter()
        .filter(|p| p.r#type != ParamType::File)
        .cloned()
        .collect();
    let bound = bind_with(
        step,
        &bindable,
        &what,
        level,
        siblings,
        exposed,
        before,
        diagnostics,
    );
    // A plugin gate's inputs are sent to the plugin: a secret or the
    // server's environment never renders into them. Refused here rather
    // than when the gate is reached.
    for (name, raw) in &step.with {
        for i in cel::scan_interpolations(raw).0 {
            let Ok(reads) = cel::reads(raw[i.inner].trim()) else {
                continue;
            };
            for var in ["secrets", "env"] {
                if reads.iter().any(|r| r.var == var) {
                    diagnostics.push(format!(
                        "step `{}`: `with.{name}` reads `{var}`; the inputs of {what} are sent \
                         to the plugin, so they cannot read `{var}`",
                        step.id
                    ));
                }
            }
        }
    }
    if let (Some((l, _)), Some(When(w))) = (level.library, &step.when) {
        let mut errors = Vec::new();
        check_reads(
            w,
            Written::Guard,
            level,
            "when",
            &mut Vec::new(),
            &mut errors,
        );
        diagnostics.extend(
            errors
                .into_iter()
                .map(|e| format!("library `{l}`, step `{}`: {e}", step.id)),
        );
    }
    // A `skip_when` written on the invoke Step reads that Step's scope, the
    // gate's caller (ADR-0094 §5): it is checked here, and what it reads
    // joins the caller's views beside what the `with:` templates read.
    let mut skip_needs: Vec<String> = Vec::new();
    let (skip_view, skip_run_steps) = match &step.skip_when {
        Some(expr) => {
            let at = match level.library {
                Some((l, _)) => format!("library `{l}`, step `{}`:", step.id),
                None => format!("step `{}`:", step.id),
            };
            let who = format!("{at} `skip_when`");
            let mut reads = Vec::new();
            let mut errors = Vec::new();
            check_reads(
                expr,
                Written::Condition,
                level,
                "skip_when",
                &mut reads,
                &mut errors,
            );
            diagnostics.extend(errors.into_iter().map(|e| format!("{at} {e}")));
            let view = output_view(
                &reads,
                siblings,
                exposed,
                &step.needs.0,
                &who,
                level,
                diagnostics,
                &mut skip_needs,
            );
            let run_steps = status_view(&[expr.trim()], siblings, &who, level, diagnostics);
            (view, run_steps)
        }
        None => Default::default(),
    };
    let instances = match libs.expand_step(step) {
        Ok(v) => v,
        Err(msg) => {
            diagnostics.push(msg);
            return Vec::new();
        }
    };
    let link = OriginEntry {
        kind: OriginKind::Plugin,
        name: installation.to_string(),
        source: None,
        content_hash: def.manifest_sha256.clone(),
    };
    instances
        .into_iter()
        .map(|inv| {
            let mut node = inv.clone();
            node.invoke = None;
            node.with = BTreeMap::new();
            node.when = None;
            // The invoke step's `gate:` holds the gate's settings; its
            // kind is the plugin's.
            node.gate = Some(Gate {
                kind: Some("plugin".to_string()),
                ..inv.gate.clone().unwrap_or_default()
            });
            node.plugin_gate = Some(PluginGateSpec {
                installation: installation.to_string(),
                gate: gate.to_string(),
                outputs: def.interface.outputs.clone(),
                connections: connections.clone(),
            });
            for n in bound.with_needs.iter().chain(&skip_needs) {
                if !node.needs.0.contains(n) {
                    node.needs.0.push(n.clone());
                }
            }
            // The secrets the plugin gets, as a Step's that names them: a
            // Rerun of the gate is held to the same rules.
            node.secret_inputs = bound
                .bindings
                .iter()
                .filter_map(|(name, b)| match &b.value {
                    BoundValue::Secret(input) => Some(SecretInputRef {
                        input: input.clone(),
                        name: name.clone(),
                        env: false,
                    }),
                    _ => None,
                })
                .collect();
            // The `with:` templates and the `skip_when` render in the invoke
            // step's scope: this level's, with the outputs they read and
            // this copy's coordinate.
            let mut caller = level.scope.clone();
            caller.outputs = bound.caller_view.clone();
            caller.outputs.extend(skip_view.clone());
            caller.run_steps = bound.caller_run_steps.clone();
            caller.run_steps.extend(skip_run_steps.clone());
            caller.matrix = inv.matrix_values.clone();
            node.scope = Some(Scope {
                inputs: ScopeInputs::Bound(bound.bindings.clone()),
                outputs: BTreeMap::new(),
                matrix: BTreeMap::new(),
                caller: Some(Box::new(caller)),
                run_steps: BTreeMap::new(),
                run_lists: BTreeMap::new(),
            });
            node.origin = vec![link.clone()];
            if let Some(When(w)) = &inv.when {
                node.guards.push(Guard {
                    caller_hops: 1,
                    when: w.clone(),
                });
            }
            node
        })
        .collect()
}

/// The connection an `invoke: plugin:` Step chooses for each slot it names
/// (ADR 0097 §2), checked: the plugin declares the slot (an offline
/// stand-in accepts any), and the value is a connection name or exactly one
/// read of an input known when the Run is created ([`connection_input_problem`]).
/// Whether a name is bound, and whether the slot holds several, is Run
/// creation's to decide. Every copy of a matrix invoke gets the same map.
fn plugin_connections(
    step: &StepSpec,
    installation: &str,
    def: &PluginGateDef,
    level: &Level<'_>,
    diagnostics: &mut Vec<String>,
) -> BTreeMap<String, ConnectionChoice> {
    let mut out = BTreeMap::new();
    let Some(invoke) = &step.invoke else {
        return out;
    };
    let at = match level.library {
        Some((l, _)) => format!("library `{l}`, step `{}`:", step.id),
        None => format!("step `{}`:", step.id),
    };
    for (slot, choice) in ReadInvoke::of(invoke).connection_choices() {
        if let Some(slots) = def.connection_slots.as_ref().filter(|s| !s.contains(slot)) {
            let declared = if slots.is_empty() {
                "none".to_string()
            } else {
                slots
                    .iter()
                    .map(|s| format!("`{s}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            diagnostics.push(format!(
                "{at} plugin `{installation}` declares no connection slot `{slot}`; it declares \
                 {declared}"
            ));
            continue;
        }
        let choice = match choice {
            Ok(c) => c,
            Err(why) => {
                diagnostics.push(format!("{at} {why}"));
                continue;
            }
        };
        if let Some(name) = choice.input_name() {
            if let Some(why) = connection_input_problem(&name, level) {
                diagnostics.push(format!(
                    "{at} `connections.{slot}` reads `inputs.{name}`{why}"
                ));
                continue;
            }
        }
        out.insert(slot.to_string(), choice);
    }
    out
}

/// Why `inputs.<name>` at `level` cannot choose a connection, as the rest of
/// a sentence that begins with the read; `None` when it can. It must be
/// declared (a library's `interface.inputs`, or the Pipeline file's launch
/// parameters), a `string` or a `choice` whose options are all connection
/// names, and not bound by a caller to a template that reads `outputs` or
/// `run`: a connection is decided when the Run is created.
fn connection_input_problem(name: &str, level: &Level<'_>) -> Option<String> {
    let Some(p) = declared_input(name, level) else {
        let by = match level.library {
            Some(_) => "the library",
            None => "the Pipeline",
        };
        return Some(format!(
            ", which {by} does not declare in `interface.inputs`"
        ));
    };
    if let Some(why) = connection_type_problem(p) {
        return Some(why);
    }
    if level.late.contains(name) {
        return Some(format!(
            ": a connection is decided when the Run is created; `inputs.{name}` has no value \
             until a step launches"
        ));
    }
    (level.composed.contains(name) || bound_to_a_literal_not_a_name(name, level)).then(|| {
        ", which a caller's `with:` binds to something other than a connection name or \
         exactly `${{ inputs.<name> }}` of a `string` input or a `choice` of connection names; \
         a connection comes only from a name or a launch parameter passed down unchanged"
            .to_string()
    })
}

/// The input `inputs.<name>` reads at `level`: one the library declares, or
/// a launch parameter of the Pipeline file.
pub(super) fn declared_input<'a>(name: &str, level: &Level<'a>) -> Option<&'a ParamSpec> {
    let declared = match level.library {
        Some((_, inputs)) => inputs,
        None => level.run_params,
    };
    declared.iter().find(|p| p.name == name)
}

/// Why an input of `p`'s type cannot hold a connection name, as the rest of
/// a sentence that begins with its read; `None` for a `string`, or a
/// `choice` whose options are all connection names.
fn connection_type_problem(p: &ParamSpec) -> Option<String> {
    match p.r#type {
        _ if p.secret => Some(", which is a secret input".to_string()),
        ParamType::String => None,
        ParamType::Choice => {
            let bad = p.options.iter().flatten().find(|o| !is_connection_name(o));
            bad.map(|option| {
                format!(
                    ", whose option `{option}` is not a connection name: lowercase letters, \
                     digits and `-`, at most 63 characters, starting and ending with a letter \
                     or digit"
                )
            })
        }
        other => {
            let ty = other.as_str();
            Some(format!(
                ", which is a `{ty}`; a connection name comes only from a `string` or `choice` \
                 input"
            ))
        }
    }
}

/// Whether this level's input `name` is bound to a literal (a caller's
/// `with:` value or the input's default) that is not a connection name.
fn bound_to_a_literal_not_a_name(name: &str, level: &Level<'_>) -> bool {
    let ScopeInputs::Bound(bindings) = &level.scope.inputs else {
        return false;
    };
    bindings.get(name).is_some_and(|b| match &b.value {
        BoundValue::Literal(v) => !v.as_str().is_some_and(is_connection_name),
        BoundValue::Template(_) => false,
        // Neither a file nor a secret is a connection name.
        BoundValue::File(_) | BoundValue::Secret(_) => true,
    })
}

/// A library's or a plugin gate's inputs, bound by an invoke step's `with:`
/// (ADR-0076): see [`bind_with`].
pub(crate) struct BoundWith {
    pub(crate) bindings: BTreeMap<String, Binding>,
    /// The inputs bound to a template that reads `outputs` or `run`.
    pub(crate) late: BTreeSet<String>,
    /// The inputs bound to a template that is not exactly one read of a
    /// launch parameter or of a caller's input passed down unchanged: text
    /// built from other values, which cannot choose a connection.
    pub(crate) composed: BTreeSet<String>,
    /// The `outputs` view of the caller scope the templates render in.
    pub(crate) caller_view: BTreeMap<String, OutputSource>,
    /// The `run.steps` view of that scope ([`status_view`]).
    pub(crate) caller_run_steps: BTreeMap<String, String>,
    /// The Steps the templates read, which every inlined node needs.
    pub(crate) with_needs: Vec<String>,
}

/// Bind the inputs `inputs` (declared by `what`) from `step`'s `with:`: a
/// literal `with:` value or a default, converted to the declared type now;
/// a caller's template, kept as written, rendered in this level's scope
/// when a Step of the library launches, or when a plugin gate is reached. A
/// `with:` template is checked like any template written here.
/// `before_interface` is the diagnostics count before the target's
/// interface was checked.
#[allow(clippy::too_many_arguments)]
pub(crate) fn bind_with(
    step: &StepSpec,
    inputs: &[ParamSpec],
    what: &str,
    level: &Level<'_>,
    siblings: &[StepSpec],
    exposed: &BTreeMap<String, Option<Vec<String>>>,
    before_interface: usize,
    diagnostics: &mut Vec<String>,
) -> BoundWith {
    let at = match level.library {
        Some((l, _)) => format!("library `{l}`, step `{}`:", step.id),
        None => format!("step `{}`:", step.id),
    };
    let who = format!("{at} `with:`");
    let mut bindings: BTreeMap<String, Binding> = BTreeMap::new();
    let mut late: BTreeSet<String> = BTreeSet::new();
    let mut composed: BTreeSet<String> = BTreeSet::new();
    let mut with_reads: OutputNames = Vec::new();
    let mut with_templates: Vec<&str> = Vec::new();
    let mut unresolved: Vec<String> = Vec::new();
    for p in inputs {
        // A secret is bound by its name, never rendered (ADR 0109). Missing,
        // it is reported by `check_with`, as a missing file is.
        let given = step.with.get(&p.name);
        if let Some(bound) = given.and_then(|raw| secret_inputs::bind(p, what, raw, level)) {
            match bound {
                Ok(b) => bindings.extend(b.map(|b| (p.name.clone(), b))),
                Err(e) => diagnostics.push(format!("{at} `with.{}`: {e}", p.name)),
            }
            continue;
        }
        if p.secret {
            continue;
        }
        // A file input is bound to the caller's file input, never rendered
        // (ADR 0096 §4).
        if p.r#type == ParamType::File {
            if let Some(raw) = step.with.get(&p.name) {
                match bind_file(p, raw, level) {
                    Ok(Some(b)) => {
                        bindings.insert(p.name.clone(), b);
                    }
                    Ok(None) => {}
                    Err(e) => diagnostics.push(format!("{at} `with.{}`: {e}", p.name)),
                }
            }
            continue;
        }
        let value = match step.with.get(&p.name) {
            Some(raw) if raw.contains("${{") => {
                if let Err(e) = cel::check_interpolation(raw) {
                    diagnostics.push(format!("{at} `with.{}` {e}", p.name));
                    continue;
                }
                let mut reads = Vec::new();
                let mut errors = Vec::new();
                check_reads(
                    raw,
                    Written::Template,
                    level,
                    &format!("with.{}", p.name),
                    &mut reads,
                    &mut errors,
                );
                diagnostics.extend(errors.into_iter().map(|e| format!("{at} {e}")));
                // A Step's status, like its outputs, has a value only when a
                // Step launches.
                if !reads.is_empty()
                    || reads_late_inputs(raw, level.late)
                    || cel::scan_interpolations(raw)
                        .0
                        .iter()
                        .any(|i| reads_run(raw[i.inner.clone()].trim()))
                {
                    late.insert(p.name.clone());
                }
                // Anything but one input passed down whole (ADR 0097 §2),
                // that input itself able to hold a connection name: a
                // connection decided from it would be built from text, or
                // from a value of another type.
                let passed_down = exact_input_name(raw).filter(|n| {
                    !level.composed.contains(n)
                        && !bound_to_a_literal_not_a_name(n, level)
                        && declared_input(n, level)
                            .is_some_and(|c| connection_type_problem(c).is_none())
                });
                if passed_down.is_none() {
                    composed.insert(p.name.clone());
                }
                with_reads.extend(reads);
                with_templates.push(raw.as_str());
                BoundValue::Template(raw.clone())
            }
            Some(raw) => match params::resolve_one(p, &serde_json::Value::String(raw.clone())) {
                Ok(v) => BoundValue::Literal(v),
                Err(e) => {
                    unresolved.push(format!("`{}`: {e}", p.name));
                    continue;
                }
            },
            None => match &p.default {
                Some(d) => match params::resolve_one(p, d) {
                    Ok(v) => BoundValue::Literal(v),
                    Err(e) => {
                        unresolved.push(format!("`{}` (default): {e}", p.name));
                        continue;
                    }
                },
                // A missing required input, reported by validate_interface.
                None => continue,
            },
        };
        let binding = match value {
            BoundValue::Literal(v) => Binding::literal(v),
            BoundValue::Template(t) => Binding::template(t, p),
            BoundValue::File(f) => Binding::file(f),
            BoundValue::Secret(input) => Binding::secret(input),
        };
        bindings.insert(p.name.clone(), binding);
    }
    // `validate_interface` usually said why an input does not resolve;
    // when it did not, the resolve error is the diagnostic.
    if !unresolved.is_empty() && diagnostics.len() == before_interface {
        diagnostics.push(format!(
            "step `{}`: inputs for {what} do not resolve: {}",
            step.id,
            unresolved.join("; ")
        ));
    }
    // The Steps the `with:` templates read: every Step the library
    // inlines renders them, so each needs them (the engine gives a Step
    // the results of its own needs only). A library root already needs
    // what the invoke Step needs, so the schedule does not change.
    let mut with_needs: Vec<String> = Vec::new();
    let caller_view = output_view(
        &with_reads,
        siblings,
        exposed,
        &step.needs.0,
        &who,
        level,
        diagnostics,
        &mut with_needs,
    );
    let with_exprs: Vec<&str> = with_templates
        .iter()
        .flat_map(|t| {
            cel::scan_interpolations(t)
                .0
                .into_iter()
                .map(|i| t[i.inner].trim())
        })
        .collect();
    let caller_run_steps = status_view(&with_exprs, siblings, &who, level, diagnostics);
    BoundWith {
        bindings,
        late,
        composed,
        caller_view,
        caller_run_steps,
        with_needs,
    }
}

/// Bind the library file input `p` to the caller's file input that `raw`
/// names (ADR 0096 §4). `raw` must be exactly `${{ inputs.<name> }}` of a
/// file input: one the Pipeline declares, or one the caller, itself a
/// library, has bound to a file, which names the Run's file input in turn.
/// `Ok(None)` when the problem was already reported: `p` has no `path:`, or
/// the caller's own file input is not bound.
fn bind_file(p: &ParamSpec, raw: &str, level: &Level<'_>) -> Result<Option<Binding>, String> {
    let Some(path) = p.path.as_deref() else {
        return Ok(None);
    };
    let Some(x) = exact_input_name(raw) else {
        return Err(format!(
            "`{}` is a file input; bind it to one of your file inputs as \
             `${{{{ inputs.<name> }}}}`; a literal, a digest, an expression or a `matrix` value \
             is not a file",
            p.name
        ));
    };
    let (input, outer_max) = match level.library {
        None => match declared_input(&x, level) {
            None => return Err(format!("`inputs.{x}` is not an input of this pipeline")),
            Some(c) if c.r#type != ParamType::File => {
                return Err(format!(
                    "`inputs.{x}` is a `{}` input, not a file input",
                    c.r#type.as_str()
                ))
            }
            Some(_) => (x, None),
        },
        Some((label, _)) => {
            let bound = match &level.scope.inputs {
                ScopeInputs::Bound(bindings) => bindings.get(&x),
                ScopeInputs::Run => None,
            };
            match bound.map(|b| &b.value) {
                Some(BoundValue::File(pl)) => (pl.input().to_string(), pl.max_size()),
                Some(_) => {
                    return Err(format!(
                        "`inputs.{x}` is not a file input of library `{label}`"
                    ))
                }
                None => match declared_input(&x, level) {
                    // Declared and not bound: its caller's `with:` was
                    // reported already.
                    Some(c) if c.r#type == ParamType::File => return Ok(None),
                    Some(_) => {
                        return Err(format!(
                            "`inputs.{x}` is not a file input of library `{label}`"
                        ))
                    }
                    None => {
                        return Err(format!("`inputs.{x}` is not an input of library `{label}`"))
                    }
                },
            }
        }
    };
    let max_size = match (p.max_size, outer_max) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    Ok(Some(Binding::file(crate::scope::FilePlacement::new(
        input, path, max_size,
    ))))
}

/// The scope that the templates written at one level of `invoke:` nesting
/// read (ADR-0076).
pub(crate) struct Level<'a> {
    /// Its `inputs` and its callers; `outputs` and `matrix` are set for each
    /// Step or `with:` that reads them.
    pub(crate) scope: &'a Scope,
    /// The library inlined at this level and the inputs it declares; `None`
    /// for the Pipeline file.
    pub(crate) library: Option<(&'a str, &'a [ParamSpec])>,
    /// This level's inputs bound to a caller's template that reads
    /// `outputs`, directly or through the caller's own inputs: they have no
    /// value until a Step launches, so a `when:` cannot read them.
    pub(crate) late: &'a BTreeSet<String>,
    /// This level's inputs a caller binds to text other than one launch
    /// parameter or caller input passed down unchanged ([`BoundWith::composed`]):
    /// they cannot choose a connection. Empty for the Pipeline file.
    pub(crate) composed: &'a BTreeSet<String>,
    /// The Pipeline file's launch parameters (its `interface.inputs`), which
    /// its `${{ inputs.<name> }}` reads; empty inside a library, whose inputs
    /// are in [`library`](Self::library).
    pub(crate) run_params: &'a [ParamSpec],
}

/// The `outputs.<name>` reads of templates written at one level: each name
/// with the result read from it, when that is a constant.
pub(crate) type OutputNames = Vec<(String, Option<String>)>;

/// What is being checked by [`check_reads`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Written {
    /// A `${{ … }}` template, rendered when a Step launches.
    Template,
    /// A `when:` expression, decided when the Run is created.
    Guard,
    /// A gate's `approve_when` (ADR-0091 §2) or a Step's `skip_when`
    /// (ADR-0094): one expression, decided when the Step is reached, so it
    /// reads `outputs` as a template does.
    Condition,
}

/// Check what a template (or a `when:` expression) written at `level` reads,
/// by the CEL parser (ADR-0076). Pushes the static `outputs.<name>` reads
/// onto `outputs` and each problem onto `errors`, naming `field`:
///
/// - inside a library, an `inputs.<name>` the library does not declare;
/// - an `outputs` read whose Step is computed (`outputs[k]`): the compiler
///   must know the Step, to give the reading Step its view and its `needs`;
/// - in a library `when:`, any `outputs` read, and a read of an input bound
///   to a caller's template that reads `outputs`: no Step has run when the
///   Run is created.
///
/// An expression that does not parse is left to [`validate`] (a `with:`
/// value is checked by the caller).
pub(crate) fn check_reads(
    text: &str,
    written: Written,
    level: &Level<'_>,
    field: &str,
    outputs: &mut OutputNames,
    errors: &mut Vec<String>,
) {
    let exprs: Vec<&str> = match written {
        Written::Guard | Written::Condition => vec![text],
        Written::Template => cel::scan_interpolations(text)
            .0
            .into_iter()
            .map(|i| text[i.inner].trim())
            .collect(),
    };
    for expr in exprs {
        let Ok(reads) = cel::reads(expr) else {
            continue;
        };
        for r in reads {
            match r.var.as_str() {
                "inputs" => {
                    if let (Some((label, declared)), Some(name)) = (level.library, &r.first) {
                        if !declared.iter().any(|p| &p.name == name) {
                            errors.push(format!(
                                "`{field}` reads `inputs.{name}`, which library `{label}` does \
                                 not declare in `interface.inputs`"
                            ));
                        }
                    }
                    if written == Written::Guard {
                        let late = match &r.first {
                            Some(name) => level.late.contains(name).then(|| name.clone()),
                            None => level.late.first().cloned(),
                        };
                        if let Some(name) = late {
                            errors.push(format!(
                                "`{field}` reads `inputs.{name}`, which the caller binds to a \
                                 template that reads `outputs` or `run`; a `when:` is decided \
                                 when the Run is created, before any Step has run"
                            ));
                        }
                    }
                }
                "outputs" => {
                    if written == Written::Guard {
                        errors.push(format!(
                            "`{field}` reads `outputs`; a `when:` in a library is decided when \
                             the Run is created, before any Step has run"
                        ));
                        continue;
                    }
                    match r.first {
                        Some(name) => outputs.push((name, r.second)),
                        None => errors.push(format!(
                            "`{field}` reads `outputs` in a form the compiler cannot resolve to \
                             a Step; read a Step's outputs as `outputs.<id>` or \
                             `outputs[\"<id>\"]`"
                        )),
                    }
                }
                _ => {}
            }
        }
    }
}

/// Whether a template reads an input of `late` (or `inputs` whole while any
/// input is late).
fn reads_late_inputs(template: &str, late: &BTreeSet<String>) -> bool {
    if late.is_empty() {
        return false;
    }
    cel::scan_interpolations(template).0.iter().any(|i| {
        cel::reads(template[i.inner.clone()].trim()).is_ok_and(|reads| {
            reads.iter().any(|r| {
                r.var == "inputs" && r.first.as_ref().is_none_or(|name| late.contains(name))
            })
        })
    })
}

/// The `run.steps` view of the expressions written at a library level:
/// each Step id read as `run.steps.<id>.status`, and each matrix Step read
/// as the list `run.steps.<id>` (ADR-0095 §1), mapped to itself as the
/// library names it, and namespaced with the library's other ids as it is
/// inlined ([`namespace_view`]); a matrix Step's entry becomes the list of
/// its legs once the matrix expands. A library reads only its own Steps, so
/// a name that is not one is refused, and so is an invoke Step, which has
/// no status of its own. Whether the Step is upstream of the reader, and
/// how a list is read, is checked once the Pipeline is compiled. Empty at
/// the Pipeline file's level, whose templates read Step ids as compiled.
/// `who` begins each message.
fn status_view(
    exprs: &[&str],
    siblings: &[StepSpec],
    who: &str,
    level: &Level<'_>,
    diagnostics: &mut Vec<String>,
) -> BTreeMap<String, String> {
    let mut view = BTreeMap::new();
    let Some((label, _)) = level.library else {
        return view;
    };
    let own = |s: &&StepSpec| is_own_node(s);
    for expr in exprs {
        let Ok(reads) = cel::reads(expr) else {
            continue;
        };
        for r in &reads {
            // A matrix Step of the library, read as a list in any form.
            if let (Some("steps"), Some(name)) = (r.first.as_deref(), r.second.as_deref()) {
                if r.var == "run"
                    && siblings
                        .iter()
                        .filter(own)
                        .any(|s| s.id == name && s.matrix.is_some())
                {
                    view.insert(name.to_string(), name.to_string());
                    continue;
                }
            }
            // A read of another form is reported with the compiled Pipeline.
            let Some(Ok(name)) = status_read(r) else {
                continue;
            };
            if view.contains_key(name) {
                continue;
            }
            let read = format!("{who} reads `run.steps.{name}.status`");
            if let Some(s) = siblings.iter().find(|s| s.id == name) {
                if !own(&s) {
                    diagnostics.push(invoke_status_read(&read, name, true));
                    continue;
                }
            } else if !siblings.iter().filter(own).any(|s| {
                s.matrix.is_some()
                    && name
                        .strip_prefix(s.id.as_str())
                        .is_some_and(|r| r.starts_with('['))
            }) {
                diagnostics.push(format!(
                    "{read}, which is not a Step of library `{label}`; a library reads the \
                     status of its own Steps only"
                ));
                continue;
            }
            view.insert(name.to_string(), name.to_string());
        }
    }
    view
}

/// What each invoke Step in `steps` exposes: its id → its exposed output
/// names, or `None` when they cannot be read (a matrixed invoke, or a
/// library that does not resolve; both are reported where the invoke is
/// inlined). A shallow read of the library's `interface:` only.
pub(super) fn exposed_outputs(
    steps: &[StepSpec],
    libs: LibsRef<'_>,
) -> BTreeMap<String, Option<Vec<String>>> {
    steps
        .iter()
        .filter_map(|s| {
            let target = invoke_of(s)?;
            // A plugin gate is one node with the invoke's id: it is read as
            // a Step, not through a view.
            if matches!(target, Ok(InvokeTarget::Plugin(_))) {
                return None;
            }
            let outputs = (s.matrix.is_none())
                .then(|| {
                    let target = target.ok()?;
                    let src = match &target {
                        InvokeTarget::File(key) => libs.files.get(key)?.as_str(),
                        InvokeTarget::Lib(name) => libs.installed.get(name)?.content.as_str(),
                        InvokeTarget::Plugin(_) => return None,
                    };
                    if src.len() > MAX_SOURCE_BYTES {
                        return None;
                    }
                    libs.exposed(&target.written(), src)
                })
                .flatten();
            Some((s.id.clone(), outputs))
        })
        .collect()
}

/// The `outputs` view of a template's reads at one level (ADR-0076): each
/// name read → a sibling Step, or a sibling invoke's exposed outputs. A
/// name that is neither is refused. A sibling Step read must be among
/// `needs`, which the reader wrote; each Step the view reads is pushed onto
/// `data_needs` (an invoke's backing Steps by their ids at this level,
/// `<invoke>/<output>`). `who` begins each message.
#[allow(clippy::too_many_arguments)] // one resolution, called from two places
fn output_view(
    reads: &OutputNames,
    siblings: &[StepSpec],
    exposed: &BTreeMap<String, Option<Vec<String>>>,
    needs: &[String],
    who: &str,
    level: &Level<'_>,
    diagnostics: &mut Vec<String>,
    data_needs: &mut Vec<String>,
) -> BTreeMap<String, OutputSource> {
    let push = |n: String, data_needs: &mut Vec<String>| {
        if !data_needs.contains(&n) {
            data_needs.push(n);
        }
    };
    let mut view = BTreeMap::new();
    for (name, field) in reads {
        if let Some(outs) = exposed.get(name) {
            // An invoke here: its exposed outputs. A read of an output it
            // does not expose, or without `needs: [<invoke>]`, is reported
            // by validate_interface.
            let Some(outs) = outs else { continue };
            for out in outs {
                if field.as_ref().is_none_or(|f| f == out) {
                    push(format!("{name}/{out}"), data_needs);
                }
            }
            view.insert(
                name.clone(),
                OutputSource::Invoke(
                    outs.iter()
                        .map(|o| (o.clone(), format!("{name}/{o}")))
                        .collect(),
                ),
            );
            continue;
        }
        // A Step here, by its id or, for a matrixed Step, one instance's id
        // (`build[os=linux]`), which its authored id fans onto.
        let sibling = siblings.iter().find(|s| {
            is_own_node(s)
                && (*name == s.id
                    || name
                        .strip_prefix(s.id.as_str())
                        .is_some_and(|r| r.starts_with('[')))
        });
        match sibling {
            Some(s) => {
                if !needs.contains(&s.id) {
                    diagnostics.push(format!(
                        "{who} reads `outputs.{}` but does not `needs: [{}]`",
                        s.id, s.id
                    ));
                }
                push(s.id.clone(), data_needs);
                view.insert(name.clone(), OutputSource::Step(name.clone()));
            }
            None => diagnostics.push(format!(
                "{who} reads `outputs.{name}`, which is not a Step {}",
                match level.library {
                    Some((l, _)) => format!("of library `{l}`"),
                    None => "of this Pipeline".to_string(),
                }
            )),
        }
    }
    view
}

/// Give a Step written in a library its scope (ADR-0076): this level's
/// `inputs` and callers, an `outputs` view of the Steps it reads, and its
/// own `when` as a guard. Each template is checked against the library's
/// interface; a Step that reads another Step's outputs must need it.
pub(crate) fn library_step_scope(
    step: &mut StepSpec,
    level: &Level<'_>,
    label: &str,
    siblings: &[StepSpec],
    exposed: &BTreeMap<String, Option<Vec<String>>>,
    diagnostics: &mut Vec<String>,
) {
    let prefix = format!("library `{label}`, step `{}`", step.id);
    let mut reads = Vec::new();
    let mut errors = Vec::new();
    let mut fields: Vec<(String, &str)> = vec![("image".to_string(), step.image.as_str())];
    fields.extend(
        step.command
            .iter()
            .enumerate()
            .map(|(i, c)| (format!("command[{i}]"), c.as_str())),
    );
    fields.extend(
        step.env
            .iter()
            .enumerate()
            .map(|(i, (_, v))| (format!("env[{i}][1]"), v.as_str())),
    );
    let mut exprs: Vec<&str> = Vec::new();
    for (field, text) in fields {
        check_reads(
            text,
            Written::Template,
            level,
            &field,
            &mut reads,
            &mut errors,
        );
        exprs.extend(
            cel::scan_interpolations(text)
                .0
                .into_iter()
                .map(|i| text[i.inner].trim()),
        );
    }
    // A Step's conditions read the library's Steps as its templates would.
    let conditions = [
        (
            "gate.approve_when",
            crate::validate::approve_when::condition_of(step),
        ),
        ("skip_when", step.skip_when.as_deref()),
    ];
    for (field, expr) in conditions {
        let Some(expr) = expr else { continue };
        check_reads(
            expr,
            Written::Condition,
            level,
            field,
            &mut reads,
            &mut errors,
        );
        exprs.push(expr.trim());
    }
    let run_steps = status_view(&exprs, siblings, &format!("{prefix}:"), level, diagnostics);
    if let Some(When(w)) = &step.when {
        check_reads(
            w,
            Written::Guard,
            level,
            "when",
            &mut Vec::new(),
            &mut errors,
        );
        step.guards.push(Guard {
            caller_hops: 0,
            when: w.clone(),
        });
    }
    errors.extend(uninterpolated_input_reads(step));
    diagnostics.extend(errors.into_iter().map(|e| format!("{prefix}: {e}")));
    let mut data_needs = Vec::new();
    let view = output_view(
        &reads,
        siblings,
        exposed,
        &step.needs.0,
        &format!("{prefix}:"),
        level,
        diagnostics,
        &mut data_needs,
    );
    // An invoke's backing Steps: `needs: [<invoke>]` reaches only its leaves.
    for n in data_needs {
        if !step.needs.0.contains(&n) {
            step.needs.0.push(n);
        }
    }
    let mut scope = level.scope.clone();
    scope.outputs = view;
    scope.run_steps = run_steps;
    step.scope = Some(scope);
}

/// Every `${{ … }}` of a library Step that reads `inputs` in a field that is
/// not rendered when the Step launches (a sidecar's image or env,
/// `results`, `artifacts`, `secrets`, cache keys, ...): it would reach the
/// Step as text, so it is refused. An expression that mentions `inputs` and
/// does not parse is refused too, since what it reads cannot be checked.
pub(crate) fn uninterpolated_input_reads(step: &StepSpec) -> Vec<String> {
    /// The fields that render (or, for `when` and `registry_auth`, are
    /// decided at Run creation, and for `skip_when` when the Step is
    /// reached), and what the compiler writes.
    const RENDERED: [&str; 11] = [
        "image",
        "command",
        "env",
        "with",
        "when",
        "skip_when",
        "registry_auth",
        "scope",
        "skip_scope",
        "guards",
        "origin",
    ];
    /// Whether `path` is the `if` of an entry of `identities`, decided at Run
    /// creation. `compile/permissions.rs` checks its form; the entry's `name`
    /// is a plain name.
    fn is_identity_if(path: &str) -> bool {
        path.strip_prefix("identities[")
            .and_then(|rest| rest.strip_suffix("].if"))
            .is_some_and(|i| i.bytes().all(|b| b.is_ascii_digit()))
    }
    fn walk(value: &serde_json::Value, path: &str, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(text) => {
                let (found, unterminated) = cel::scan_interpolations(text);
                let mut exprs: Vec<&str> =
                    found.iter().map(|i| text[i.inner.clone()].trim()).collect();
                // An unterminated `${{` is checked to the end of the text.
                if let Some(at) = unterminated {
                    exprs.push(text[at + 3..].trim());
                }
                for expr in exprs.into_iter().filter(|e| e.contains("inputs")) {
                    let top = path.split(['.', '[']).next().unwrap_or(path);
                    match cel::reads(expr) {
                        Ok(reads) if !reads.iter().any(|r| r.var == "inputs") => {}
                        Ok(_) if is_identity_if(path) => {}
                        Ok(_) => out.push(format!(
                            "`{path}` reads `inputs`, but `{top}` is not interpolated when the \
                             Step launches; a library can read its inputs only in image, \
                             command, env, when, registry_auth, identities[].if and a \
                             nested invoke's with:"
                        )),
                        Err(e) => out.push(format!(
                            "`{path}` mentions `inputs` and does not parse, so its reads cannot \
                             be checked: {e}"
                        )),
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    walk(item, &format!("{path}[{i}]"), out);
                }
            }
            serde_json::Value::Object(fields) => {
                for (k, v) in fields {
                    if path.is_empty() && RENDERED.contains(&k.as_str()) {
                        continue;
                    }
                    let key = if path.is_empty() {
                        k.clone()
                    } else {
                        format!("{path}.{k}")
                    };
                    walk(&serde_json::Value::String(k.clone()), &key, out);
                    walk(v, &key, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    match serde_json::to_value(step) {
        Ok(value) => walk(&value, "", &mut out),
        Err(e) => out.push(format!("cannot be checked for `inputs` reads: {e}")),
    }
    out
}

/// Namespace the Step ids a scope's `outputs` and `run.steps` views name:
/// they were ids in a library, and are `<invoke>/<id>` in its caller.
pub(crate) fn namespace_view(scope: &mut Scope, ns: &impl Fn(&str) -> String) {
    for id in scope.run_steps.values_mut() {
        *id = ns(id);
    }
    for source in scope.outputs.values_mut() {
        match source {
            OutputSource::Step(id) => *id = ns(id),
            OutputSource::Invoke(exposed) => {
                for id in exposed.values_mut() {
                    *id = ns(id);
                }
            }
            OutputSource::Instances(instances) => {
                for i in instances {
                    i.step = ns(&i.step);
                }
            }
        }
    }
}

/// Give a Step written in the Pipeline file a scope when it reads an
/// invoke's exposed output (ADR-0041 §2, ADR-0076): `outputs.<invoke>` is
/// a view of the invoke's backing Steps, `<invoke>/<output>`. Its `inputs`
/// stay the Run's launch parameters, and every other Step it reads is named
/// by its own id, as for a Step with no scope ([`compile_libs`] adds those
/// once its `needs` are final). The engine gives a Step the results of its
/// direct needs only, and `needs: [<invoke>]` reaches the library's leaves,
/// so the Step also needs each backing Step it reads, which need not be a
/// leaf. A read of an output the invoke does not expose, or without `needs:
/// [<invoke>]`, is reported by `validate_interface`.
pub(crate) fn invoke_output_scope(
    step: &mut StepSpec,
    exposed: &BTreeMap<String, Option<Vec<String>>>,
) {
    let mut view = BTreeMap::new();
    let mut backing = Vec::new();
    for expr in own_templates(step).iter().flat_map(|w| w.exprs()) {
        let Ok(reads) = cel::reads(expr) else {
            continue;
        };
        for r in reads.into_iter().filter(|r| r.var == "outputs") {
            let Some(name) = r.first else { continue };
            let Some(Some(outs)) = exposed.get(&name) else {
                continue;
            };
            for out in outs {
                if r.second.as_ref().is_none_or(|f| f == out) {
                    backing.push(format!("{name}/{out}"));
                }
            }
            view.insert(
                name.clone(),
                OutputSource::Invoke(
                    outs.iter()
                        .map(|o| (o.clone(), format!("{name}/{o}")))
                        .collect(),
                ),
            );
        }
    }
    if view.is_empty() {
        return;
    }
    for b in backing {
        if !step.needs.0.contains(&b) {
            step.needs.0.push(b);
        }
    }
    step.scope = Some(Scope {
        outputs: view,
        ..Scope::run()
    });
}

/// What an invoke step carries onto each Step and gate it inlines
/// (ADR-0076 §1). Its `timeout`, `resources` and `placement_profiles` apply to
/// a Step that is not a gate, only where the library Step leaves the field
/// unset: the library's own value wins (`resources` per axis: a library Step
/// that sets the CPU or the memory request or limit keeps that axis whole, see
/// [`Resources::or_defaults`](crate::Resources::or_defaults)). Its `when` becomes a [`Guard`] of each, read in the
/// invoke Step's own scope. `env` never carries, and `placement_profiles`
/// never carries onto a Step with `forge_token` (ADR-0076 §1): a placement
/// profile is an arbitrary Pod patch, so a caller could otherwise place a
/// Step holding a long-lived forge token next to its own. It does carry onto
/// a Step with `registry_auth` or a `security.sandbox` (ADR-0018 amendment of
/// 2026-11-12): profiles are written by the operator and an author can only
/// name one, and a build for another architecture needs that architecture's
/// nodes. A profile that carries a registry credential is marked
/// [`PlacementProfile::registry_auth_only`] by the operator, and the executor
/// refuses to apply it to any Step but a `registry_auth` Step the launch
/// found eligible for a credential; so a list naming one fails the sandboxed
/// build Step, and the author writes the map form instead. Written as a map
/// from library Step id, each Step gets only its own entry. `lib_step` is the
/// Step's id in the library. An instance of a matrix Step is placed by the
/// first that applies: an inner invoke's coordinate key that names it, then
/// the inner invoke's plain key for the Step, then this list.
pub(crate) fn carry_invoke_fields(invoke: &StepSpec, lib_step: &str, inst: &mut StepSpec) {
    if !inst.is_gate() {
        if inst.timeout.is_none() {
            inst.timeout = invoke.timeout;
        }
        inst.resources = inst.resources.or_defaults(&invoke.resources);
        // A matrix Step an inner invoke placed by coordinate keys gets this
        // list too: when its matrix expands, an instance a coordinate key
        // names takes that key's profiles instead.
        if inst.placement_profiles.is_empty() && inst.forge_token.is_none() {
            inst.placement_profiles = PlacementProfiles::List(
                invoke
                    .placement_profiles
                    .for_library_step(lib_step)
                    .to_vec(),
            );
        }
    }
}

/// Check an invoke step's per-Step `placement_profiles` map against the
/// library it inlines (`lib` as written, `resolved` after its own invokes
/// and matrix inputs), and return its coordinate keys by library Step id.
///
/// A key is a library Step id (`build`: every instance of a matrix Step
/// that no coordinate key names), or a coordinate of a matrix Step the
/// library writes itself: `<step>[<dimension>=<value>]`, with one or more
/// `<dimension>=<value>` pairs separated by `,` (`build[arch=linux/arm64]`).
/// An instance is placed by the coordinate key whose pairs it has; two keys
/// that could both place one instance are refused.
pub(crate) fn placement_map(
    invoke: &StepSpec,
    map: &BTreeMap<String, Vec<String>>,
    lib: &PipelineIr,
    resolved: &[StepSpec],
    label: &str,
    diagnostics: &mut Vec<String>,
) -> BTreeMap<String, Vec<CoordinatePlacement>> {
    let at = format!("step `{}`: `placement_profiles`", invoke.id);
    let mut coordinate: BTreeMap<String, Vec<CoordinatePlacement>> = BTreeMap::new();
    // Each key must place a Step or an instance no other key places, and a
    // Pipeline compiles to at most MAX_COMPILED_STEPS Steps: a bound on the
    // keys, and so on the work of comparing them.
    let limit = 2 * MAX_COMPILED_STEPS;
    if map.len() > limit {
        diagnostics.push(format!(
            "{at} has {} keys; the limit is {limit}, twice the most Steps a Pipeline compiles to",
            map.len()
        ));
        return coordinate;
    }
    for (key, names) in map {
        // The budget reports that the compiler stopped (`inline_invokes`
        // checks it once more after the last Step).
        if diagnostics.len() >= MAX_INLINE_DIAGNOSTICS {
            break;
        }
        if names.iter().any(|p| p.trim().is_empty()) {
            diagnostics.push(format!(
                "step `{}`: `placement_profiles.{key}` contains an empty profile name",
                invoke.id
            ));
        }
        // A key that is a library Step id is one, `[` or not.
        let (id, pairs) = if !key.contains('[') || lib.steps.iter().any(|s| &s.id == key) {
            (key.as_str(), None)
        } else {
            match parse_coordinate_key(key) {
                Some((id, pairs)) => (id, Some(pairs)),
                None => {
                    diagnostics.push(format!(
                        "{at} key `{key}` is neither a step id nor a coordinate \
                         `<step>[<dimension>=<value>]`"
                    ));
                    continue;
                }
            }
        };
        let Some(target) = lib.steps.iter().find(|s| s.id == id) else {
            let hint = match pairs {
                None => coordinate_key_hint(key, resolved),
                Some(_) => String::new(),
            };
            diagnostics.push(format!(
                "{at} names step `{id}`, which library `{label}` does not have{hint}"
            ));
            continue;
        };
        if target.forge_token.is_some() {
            diagnostics.push(format!(
                "{at} names step `{id}` of library `{label}`, which has `forge_token`; an \
                 invoke gives such a step no placement profile"
            ));
            continue;
        }
        if !target.placement_profiles.is_empty() {
            diagnostics.push(format!(
                "{at} names step `{id}` of library `{label}`, which sets its own placement \
                 profiles; the library's own value wins, so these would never apply"
            ));
            continue;
        }
        let Some(pairs) = pairs else { continue };
        if target.invoke.is_some() {
            diagnostics.push(format!(
                "{at} key `{key}` names step `{id}` of library `{label}`, which is an invoke \
                 step; a coordinate key places the instances of a matrix Step the library \
                 writes itself, so write the key `{id}`"
            ));
            continue;
        }
        // A Step whose matrix input did not resolve is reported already.
        let Some(this) = resolved.iter().find(|s| s.id == id) else {
            continue;
        };
        let Some(matrix) = &this.matrix else {
            diagnostics.push(format!(
                "{at} key `{key}` names a matrix coordinate, but step `{id}` of library \
                 `{label}` has no matrix; write the key `{id}`"
            ));
            continue;
        };
        let before = diagnostics.len();
        let mut coord: BTreeMap<String, String> = BTreeMap::new();
        for (dim, value) in pairs {
            match matrix.dimensions.get(dim).map(MatrixDimension::values) {
                None => diagnostics.push(format!(
                    "{at} key `{key}` names dimension `{dim}`, which the matrix of step `{id}` \
                     of library `{label}` does not have (it has: {})",
                    shown_list(matrix.dimensions.keys().map(String::as_str))
                )),
                Some(Some(values)) if !values.iter().any(|v| v == value) => {
                    diagnostics.push(format!(
                        "{at} key `{key}` names `{dim}={value}`, which is not a value of \
                         dimension `{dim}` of step `{id}` of library `{label}` (its values: {})",
                        shown_list(values.iter().map(String::as_str))
                    ))
                }
                Some(_) => {}
            }
            if coord.insert(dim.to_string(), value.to_string()).is_some() {
                diagnostics.push(format!("{at} key `{key}` names dimension `{dim}` twice"));
            }
        }
        if diagnostics.len() > before {
            continue;
        }
        let earlier = coordinate.entry(id.to_string()).or_default();
        if let Some(other) = earlier.iter().find(|o| {
            o.coordinate
                .iter()
                .all(|(k, v)| coord.get(k).is_none_or(|w| w == v))
        }) {
            diagnostics.push(format!(
                "{at} keys `{}` and `{key}` can both name one instance of step `{id}` of \
                 library `{label}`; give each instance at most one key",
                other.key
            ));
            continue;
        }
        earlier.push(CoordinatePlacement {
            key: key.clone(),
            coordinate: coord,
            profiles: names.clone(),
        });
    }
    coordinate
}

/// The first 10 of `items`, each cut to 80 characters, joined by `, `, then
/// `, and <n> more` for the rest: a list a diagnostic quotes.
fn shown_list<'a>(items: impl Iterator<Item = &'a str>) -> String {
    const MAX_SHOWN: usize = 10;
    let mut shown: Vec<String> = Vec::new();
    let mut more = 0usize;
    for item in items {
        if shown.len() < MAX_SHOWN {
            shown.push(cel::shown(item));
        } else {
            more += 1;
        }
    }
    let mut out = shown.join(", ");
    if more > 0 {
        out.push_str(&format!(", and {more} more"));
    }
    out
}

/// A coordinate key of `placement_profiles`, `<step>[<dim>=<value>,…]`, as
/// the step id and its pairs; `None` when the key is not of that form.
fn parse_coordinate_key(key: &str) -> Option<(&str, Vec<(&str, &str)>)> {
    let (id, rest) = key.split_once('[')?;
    let inner = rest.strip_suffix(']')?;
    if id.is_empty() || inner.contains(['[', ']']) {
        return None;
    }
    let pairs = inner
        .split(',')
        .map(|p| {
            p.split_once('=')
                .filter(|(d, v)| !d.is_empty() && !v.is_empty() && !v.contains('='))
        })
        .collect::<Option<Vec<_>>>()?;
    Some((id, pairs))
}

/// For a `placement_profiles` key that names no library Step: the
/// coordinate keys to write when it is a value of a matrix Step's
/// dimension, the second `/`-segment of one (the architecture of
/// `os/arch[/variant]`: `amd64` for `linux/amd64`, `arm` for
/// `linux/arm/v7`), or its last.
fn coordinate_key_hint(key: &str, resolved: &[StepSpec]) -> String {
    /// The most keys a hint names.
    const MAX_HINTS: usize = 3;
    let mut keys: Vec<String> = Vec::new();
    'steps: for s in resolved.iter().filter(|s| !s.id.contains('/')) {
        for (dim, values) in s.matrix.iter().flat_map(|m| m.dimensions.iter()) {
            for v in values.values().unwrap_or_default() {
                // `os/arch[/variant]`: the old key was the architecture
                // (`arm` for `linux/arm/v7`); a value without `/` is
                // matched whole.
                let mut parts = v.split('/');
                let arch = match (parts.next(), parts.next()) {
                    (Some(_), Some(arch)) => arch,
                    _ => v.as_str(),
                };
                if v == key || arch == key || v.rsplit('/').next() == Some(key) {
                    keys.push(format!("`{}`", cel::shown(&format!("{}[{dim}={v}]", s.id))));
                    if keys.len() == MAX_HINTS {
                        break 'steps;
                    }
                }
            }
        }
    }
    if keys.is_empty() {
        String::new()
    } else {
        format!(
            "; to place one instance of a matrix Step, write its coordinate: {}",
            keys.join(" or ")
        )
    }
}

/// Namespace one `needs`/`inputs` reference of a library step: prefix it if it
/// points at a sibling library step, leave it otherwise (a library is meant to
/// be self-contained; a stray external ref is left for `validate` to flag).
pub(crate) fn namespace_ref(
    r: &str,
    internal: &BTreeSet<&str>,
    ns: &impl Fn(&str) -> String,
) -> String {
    if internal.contains(r) {
        ns(r)
    } else {
        r.to_string()
    }
}

/// Rewrite a `needs`/`inputs` list through the invoke seam: a reference to an
/// invoke-step id becomes its library's leaf ids (de-duplicated, order-stable);
/// any other reference passes through unchanged.
pub(crate) fn rewrite_through_seam(
    refs: &[String],
    seam: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in refs {
        match seam.get(r) {
            Some(leaves) => {
                for leaf in leaves {
                    if !out.contains(leaf) {
                        out.push(leaf.clone());
                    }
                }
            }
            None => {
                if !out.contains(r) {
                    out.push(r.clone());
                }
            }
        }
    }
    out
}
