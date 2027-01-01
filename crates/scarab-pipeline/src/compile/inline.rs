//! Inlining `invoke:` steps (ADR-0038): each library's steps namespaced under
//! the invoking step, level by level.

use super::LibsRef;
use crate::compile::bind::{
    bind_with, carry_invoke_fields, check_reads, exposed_outputs, invoke_output_scope,
    library_step_scope, namespace_ref, namespace_view, placement_map, plugin_gate_nodes,
    rewrite_through_seam, BoundWith, Written,
};
use crate::compile::level::Level;
use crate::compile::library::{is_plugin_invoke, parse_invoke_target, InvokeTarget, ReadInvoke};
use crate::compile::limits::{
    ir_too_large, json_len, source_too_large, too_many_steps, MAX_COMPILED_IR_BYTES,
    MAX_COMPILED_STEPS, MAX_INLINE_DIAGNOSTICS, MAX_INVOKE_DEPTH, MAX_INVOKE_EXPANSIONS,
    MAX_SOURCE_BYTES,
};
use crate::compile::matrix::{matrix_skip_when_needed, needs_on_no_steps, resolve_matrix_inputs};
use crate::compile::permissions;
use crate::compile::secret_inputs;
use crate::ir::moved_gate_keys;
use crate::ir::{PipelineKind, RETIRED_DEPLOYMENTS};
use crate::params::{ParamSpec, ParamType};
use crate::scope::{Guard, Scope, ScopeInputs};
use crate::step::{Needs, OriginEntry, OriginKind, PlacementProfiles, StepSpec, When};
use crate::validate::interface::validate_interface;
use std::collections::{BTreeMap, BTreeSet};

/// Inline every `invoke:` step (ADR-0038, ADR-0076) into a flat step list
/// with no invoke steps left. **Recursive**: a library that itself invokes is
/// expanded to full depth, ids namespacing correctly at each level
/// (`deploy/db/migrate`).
///
/// Termination (ADR-0038): a direct or indirect invoke **cycle** is rejected
/// with a diagnostic naming the offending path, and a hard **depth cap**
/// ([`MAX_INVOKE_DEPTH`]) bounds nesting.
///
/// Work is bounded too (see [`Budget`]): every `invoke:` step expanded counts,
/// failing ones included, and the compiler stops after
/// [`MAX_INLINE_DIAGNOSTICS`] problems.
pub(super) fn inline_invokes(
    steps: &[StepSpec],
    run_params: &[ParamSpec],
    libs: LibsRef<'_>,
) -> Result<Vec<StepSpec>, Vec<String>> {
    let mut diagnostics = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut budget = Budget::default();
    // The Pipeline file's own scope: `inputs` are the Run's launch parameters.
    let root = Scope::run();
    let late = BTreeSet::new();
    let composed = BTreeSet::new();
    let level = Level {
        scope: &root,
        library: None,
        late: &late,
        composed: &composed,
        run_params,
    };
    let out = inline_level(
        steps,
        libs,
        &level,
        &mut stack,
        &mut budget,
        &mut diagnostics,
    );
    // A level checks the budget before each Step; the last Step of a level
    // (an invoke's `placement_profiles` check, say) can spend it with none
    // left to check it, so the note that the compiler stopped is added here.
    budget.spent(&mut diagnostics);
    if diagnostics.is_empty() {
        Ok(out)
    } else {
        Err(diagnostics)
    }
}

/// What one compile may still spend on `invoke:` inlining.
#[derive(Default)]
struct Budget {
    /// `invoke:` steps expanded so far, failing ones included.
    expansions: usize,
    /// Set, with one diagnostic, once a limit is passed; every level then
    /// returns at once.
    stopped: bool,
}

impl Budget {
    /// Stop, saying why, unless already stopped.
    fn stop(&mut self, why: String, diagnostics: &mut Vec<String>) {
        if !self.stopped {
            self.stopped = true;
            diagnostics.push(why);
        }
    }

    /// Whether to stop before the next step: already stopped, or
    /// [`MAX_INLINE_DIAGNOSTICS`] problems found.
    fn spent(&mut self, diagnostics: &mut Vec<String>) -> bool {
        if diagnostics.len() >= MAX_INLINE_DIAGNOSTICS {
            self.stop(
                format!(
                    "the compiler stopped after {MAX_INLINE_DIAGNOSTICS} problems; fix these and \
                     compile again to see any others"
                ),
                diagnostics,
            );
        }
        self.stopped
    }
}

/// One library on the current invoke path.
struct Frame {
    /// The target as written (`file:…`, `lib:…`): the cycle key.
    written: String,
    /// How messages name it: a file by its path, an installed library by
    /// `lib:<name>`.
    label: String,
    /// An installed (`lib:`) library, which may invoke only `lib:` and
    /// `plugin:` targets (ADR-0076 §1).
    installed: bool,
}

/// The Step fields an invoke step may set (ADR-0076 §1), besides `id`,
/// `invoke` and `with`. Each other field that is set is a compile error
/// naming it, so nothing on an invoke step is dropped without a word.
fn invoke_step_extra_fields(step: &StepSpec) -> Vec<&'static str> {
    let set = [
        ("image", !step.image.is_empty()),
        ("command", !step.command.is_empty()),
        ("env", !step.env.is_empty()),
        ("secrets", !step.secrets.is_empty()),
        ("identities", !step.identities.is_empty()),
        ("security", step.security.is_some()),
        ("clone", step.clone.is_some()),
        ("forge_token", step.forge_token.is_some()),
        ("registry_auth", step.registry_auth.asks()),
        ("build", step.build.is_some()),
        ("artifacts", !step.artifacts.is_empty()),
        ("inputs", step.inputs.is_some()),
        ("outputs", step.outputs.is_some()),
        ("cache", step.cache.is_some()),
        ("retry", step.retry.is_some()),
        ("allow_failure", step.allow_failure.is_some()),
        ("check_lane", step.check_lane.is_some()),
        ("k8s_overlay", step.k8s_overlay.is_some()),
        ("matrix_values", !step.matrix_values.is_empty()),
        ("services", !step.services.is_empty()),
        ("uses", !step.uses.is_empty()),
        ("results", !step.results.is_empty()),
    ];
    set.into_iter()
        .filter(|(_, s)| *s)
        .map(|(f, _)| f)
        .collect()
}

/// A library Step's `registry_auth` taken from an input must name one the
/// library declares as a `boolean`: Run creation decides it from that
/// input's value in the library's scope. Text that is not one input read is
/// refused by [`validate`](crate::validate), with every Step's.
fn check_registry_auth_input(
    step: &StepSpec,
    label: &str,
    declared: &[ParamSpec],
    diagnostics: &mut Vec<String>,
) {
    let Some(name) = step.registry_auth.input_name() else {
        return;
    };
    let at = format!(
        "library `{label}`, step `{}`: `registry_auth` reads `inputs.{name}`",
        step.id
    );
    match declared.iter().find(|p| p.name == name) {
        None => diagnostics.push(format!(
            "{at}, which the library does not declare in `interface.inputs`"
        )),
        Some(p) if p.r#type != ParamType::Boolean => diagnostics.push(format!(
            "{at}, which is not a `boolean`; `registry_auth` takes its value only from a \
             `boolean` input"
        )),
        Some(_) => {}
    }
}

/// Resolve every `invoke:` in `steps` into a flat list, ids relative to *this*
/// level (an outer caller applies its own prefix). `stack` holds the libraries
/// currently being expanded on this DFS path — used for cycle detection (a
/// target already on the stack), the depth cap (its length) and the closed
/// rule for installed libraries (its last frame). `budget` stops the compile,
/// with one diagnostic, once a level's list passes [`MAX_COMPILED_STEPS`];
/// every level then returns at once. A level's list is part of the final list
/// at least once, so the check never refuses a Pipeline under the cap.
///
/// Each library invocation is a scope (ADR-0076): a library Step gets a
/// [`Scope`] whose `inputs` are the invocation's bindings, whose `outputs`
/// name the library's own Steps, and whose caller is the scope of the invoke
/// Step that wrote the `with:`. Nothing a caller writes is inserted into a
/// library's text.
fn inline_level(
    steps: &[StepSpec],
    libs: LibsRef<'_>,
    level: &Level<'_>,
    stack: &mut Vec<Frame>,
    budget: &mut Budget,
    diagnostics: &mut Vec<String>,
) -> Vec<StepSpec> {
    let mut out: Vec<StepSpec> = Vec::new();
    // invoke-step id -> the namespaced leaf ids that a `needs: [that id]` maps to.
    let mut seam: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // What each invoke Step at this level exposes, so a sibling read before
    // the invoke is inlined resolves too.
    let exposed = exposed_outputs(steps, libs);

    // How a message names this level: nothing for the Pipeline file.
    let place = match level.library {
        Some((label, _)) => format!(" in library `{label}`"),
        None => String::new(),
    };
    // An invoke Step's id names its library's Steps (`<id>/…`) and its
    // outputs (`outputs.<id>`): it must not be any other Step's id here,
    // written before it or after it. Reported once per id.
    let mut by_id: BTreeMap<&str, (usize, bool)> = BTreeMap::new();
    for s in steps {
        let e = by_id.entry(s.id.as_str()).or_insert((0, false));
        e.0 += 1;
        e.1 |= s.invoke.is_some();
    }
    for (id, _) in by_id.iter().filter(|(_, (n, invoke))| *n > 1 && *invoke) {
        diagnostics.push(format!("duplicate step id `{id}`"));
    }
    // An inlined Step's id is split at its last `/` outside `[…]`, so the
    // brackets of every id must pair.
    for s in steps {
        if !brackets_pair(&s.id) {
            diagnostics.push(unpaired_brackets(&s.id, &place));
        }
    }
    // `<invoke instance id>/` -> the invoke Step's id: the names of the
    // Steps each invoke here inlines, which no other Step here may take.
    let mut prefixes: BTreeMap<String, String> = BTreeMap::new();

    // Stop when the list passes a cap: its length, or its stored size, which
    // only grows as outer levels namespace it.
    let mut bytes: usize = 0;
    let mut capped =
        |out: &[StepSpec], at: &str, budget: &mut Budget, diagnostics: &mut Vec<String>| {
            if out.len() > MAX_COMPILED_STEPS {
                budget.stop(too_many_steps(at), diagnostics);
            } else if let Some(last) = out.last() {
                let left = MAX_COMPILED_IR_BYTES - bytes;
                match json_len(last, left) {
                    Some(n) => bytes += n,
                    None => budget.stop(ir_too_large(at), diagnostics),
                }
            }
            budget.stopped
        };

    for step in steps {
        if budget.spent(diagnostics) {
            return out;
        }
        // In a library, a matrix dimension may take its values from an
        // input; they are known now, before the matrix expands.
        let with_values;
        let step = match (level.library, &step.matrix) {
            (Some((label, _)), Some(matrix)) => {
                match resolve_matrix_inputs(step, matrix, level, label, diagnostics) {
                    Ok(None) => step,
                    Ok(Some(matrix)) => {
                        with_values = StepSpec {
                            matrix: Some(matrix),
                            ..step.clone()
                        };
                        &with_values
                    }
                    Err(()) => continue,
                }
            }
            _ => step,
        };
        // `origin` is the compiler's record of where a Step came from
        // (ADR-0075 §2); an authored one would let a Pipeline pass a
        // library Policy by claiming another source.
        if !step.origin.is_empty() {
            let place = match stack.last() {
                Some(lib) => format!(" in library `{}`", lib.label),
                None => String::new(),
            };
            diagnostics.push(format!(
                "step `{}`{place}: `origin` is written by the compiler and cannot be set in a \
                 pipeline file",
                step.id
            ));
        }
        // A gate's settings moved under `gate:` (ADR-0091 §1); a Step that
        // still writes the flat keys is told the line to write.
        let who = match stack.last() {
            Some(lib) => format!("step `{}` in library `{}`", step.id, lib.label),
            None => format!("step `{}`", step.id),
        };
        diagnostics.extend(moved_gate_keys(
            &who,
            step.gate.as_ref(),
            step.is_invoke(),
            step.moved_gate_after.as_ref(),
            step.moved_gate_expires_after.as_ref(),
        ));
        // `approve_when` beside `gate:` is the stored shape, not a key a
        // Pipeline file writes.
        if step.flat_approve_when.is_some() {
            diagnostics.push(format!(
                "{who}: `approve_when` is a gate setting, written under `gate:`: \
                 `gate: {{ kind: manual, approve_when: <condition> }}`"
            ));
        }
        // A Step's scope decides what its templates read (ADR-0076); an
        // authored one would let a library read the Run's parameters.
        for (field, set) in [
            ("scope", step.scope.is_some()),
            ("skip_scope", step.skip_scope.is_some()),
            ("guards", !step.guards.is_empty()),
            ("plugin_gate", step.plugin_gate.is_some()),
            (
                "environment_approval_gate",
                step.environment_approval_gate.is_some(),
            ),
            (
                "identities_before_approval",
                !step.identities_before_approval.is_empty(),
            ),
            ("library_requests", !step.library_requests.is_empty()),
            ("secret_inputs", !step.secret_inputs.is_empty()),
        ] {
            if set {
                let place = match stack.last() {
                    Some(lib) => format!(" in library `{}`", lib.label),
                    None => String::new(),
                };
                diagnostics.push(format!(
                    "step `{}`{place}: `{field}` is written by the compiler and cannot be set \
                     in a pipeline file",
                    step.id
                ));
            }
        }
        let Some(invoke) = &step.invoke else {
            // `with:` supplies inputs to a library — meaningless off an invoke step.
            if !step.with.is_empty() {
                diagnostics.push(format!(
                    "step `{}`: `with:` supplies inputs to an invoked library and is only valid on an `invoke` step",
                    step.id
                ));
            }
            // In a library, its permissions check refuses them.
            if !step.targets.is_empty() && level.library.is_none() {
                diagnostics.push(format!(
                    "step `{}`: `targets` names targets for the cloud identities of an invoked \
                     library and is only valid on an `invoke` step; write `identities: \
                     [{{ name: <identity>, target: <target> }}]`",
                    step.id
                ));
            }
            let mut step = step.clone();
            secret_inputs::split_off(&mut step, level, diagnostics);
            match level.library {
                Some((label, declared)) => {
                    check_registry_auth_input(&step, label, declared, diagnostics);
                    library_step_scope(&mut step, level, label, steps, &exposed, diagnostics)
                }
                None => invoke_output_scope(&mut step, &exposed),
            }
            out.push(step);
            if capped(
                &out,
                &format!("step `{}`", out[out.len() - 1].id),
                budget,
                diagnostics,
            ) {
                return out;
            }
            continue;
        };
        // The map form's own problems (ADR 0097 §2): no kind or two, an
        // unknown key, `connections:` beside a library.
        let read = ReadInvoke::of(invoke);
        diagnostics.extend(read.problems().iter().map(|p| format!("{who}: {p}")));
        let Some(raw_target) = read.target() else {
            continue;
        };
        // Every expansion counts, so invokes that fail cannot fan out
        // without a bound.
        budget.expansions += 1;
        if budget.expansions > MAX_INVOKE_EXPANSIONS {
            budget.stop(
                format!(
                    "step `{}`: the pipeline expands more than {MAX_INVOKE_EXPANSIONS} `invoke:` \
                     steps, counting a library each time it is invoked; the limit is \
                     {MAX_INVOKE_EXPANSIONS}",
                    step.id
                ),
                diagnostics,
            );
            return out;
        }

        // An invoke step inlines a library and launches nothing itself: only
        // the fields that carry onto what it inlines are allowed (ADR-0076 §1).
        let plugin = is_plugin_invoke(raw_target);
        for field in invoke_step_extra_fields(step) {
            diagnostics.push(if plugin {
                format!(
                    "step `{}`: a plugin gate cannot set `{field}`; a gate runs nothing",
                    step.id
                )
            } else {
                format!(
                    "step `{}`: an invoke step cannot set `{field}`; set it on the library's \
                     Steps",
                    step.id
                )
            });
        }
        if plugin && !step.targets.is_empty() {
            diagnostics.push(format!(
                "step `{}`: a plugin gate cannot set `targets`; it has no cloud identity",
                step.id
            ));
        }
        // A plugin gate is one Step and takes a `skip_when`; a library has
        // no Step of its own at run time to own it (ADR-0094 §5).
        if step.skip_when.is_some() {
            if !plugin {
                diagnostics.push(format!(
                    "step `{}`: an invoke step cannot set `skip_when`: its library's Steps are \
                     copied into the Pipeline, and no one of them owns the condition; put \
                     `skip_when` on a gate the invoke step needs",
                    step.id
                ));
            } else if step.matrix.is_some() {
                diagnostics.extend(matrix_skip_when_needed(step, steps));
            }
        }
        if step.deployment_requests.is_some() || step.deployment.is_some() {
            diagnostics.push(format!("step `{}`: {RETIRED_DEPLOYMENTS}", step.id));
        }
        // Checked here, before they carry: a library Step that sets an axis
        // keeps it whole, so a bad limit on the invoke would otherwise be
        // dropped without a word.
        if !plugin {
            for problem in step.resources.problems() {
                diagnostics.push(format!("step `{}`: {problem}", step.id));
            }
        }

        let target = match parse_invoke_target(raw_target) {
            Ok(t) => t,
            Err(msg) => {
                diagnostics.push(format!("step `{}`: {msg}", step.id));
                continue;
            }
        };
        let written = target.written();
        // `gate:` on an invoke step holds a plugin gate's settings; its kind
        // is the plugin's (ADR-0091 §1).
        match (&target, &step.gate) {
            (InvokeTarget::Plugin(_), Some(gate)) if gate.kind.is_some() => {
                diagnostics.push(format!(
                    "step `{}`: a plugin gate's kind is set by its plugin; remove `kind` from \
                     `gate:`",
                    step.id
                ))
            }
            (InvokeTarget::Plugin(_), _) | (_, None) => {}
            (_, Some(_)) => diagnostics.push(format!(
                "step `{}`: `gate:` is allowed on an invoke step only for a `plugin:` gate",
                step.id
            )),
        }
        // Installed libraries are closed (ADR-0076 §1): a repository cannot
        // replace Steps inside an approved library.
        if let Some(parent) = stack.last().filter(|f| f.installed) {
            if matches!(target, InvokeTarget::File(_)) {
                diagnostics.push(format!(
                    "step `{}` in library `{}`: an installed library can invoke only `lib:` and \
                     `plugin:` targets, not `{written}`",
                    step.id, parent.label
                ));
                continue;
            }
        }
        // Where the library comes from, and how messages name it: a file by
        // its path, an installed library by `lib:<name>`. `chosen` is what
        // the org chose for its cloud identities: nothing for a file, whose
        // source is the repository.
        let no_choices = BTreeMap::new();
        let (src, kind, name, source, label, chosen) = match &target {
            InvokeTarget::File(key) => match libs.files.get(key) {
                Some(src) => (
                    src.as_str(),
                    OriginKind::File,
                    key,
                    None,
                    key.clone(),
                    &no_choices,
                ),
                None => {
                    diagnostics.push(format!(
                        "step `{}`: no library found at `{key}` (a `file:` library is read from \
                         the repository at the caller's ref)",
                        step.id
                    ));
                    continue;
                }
            },
            InvokeTarget::Lib(lib_name) => match libs.installed.get(lib_name) {
                Some(l) => (
                    l.content.as_str(),
                    OriginKind::Library,
                    lib_name,
                    Some(l.source.clone()),
                    written.clone(),
                    &l.cloud_identities,
                ),
                None => {
                    diagnostics.push(format!(
                        "step `{}`: `{written}` is not installed in this org",
                        step.id
                    ));
                    continue;
                }
            },
            InvokeTarget::Plugin(target) => {
                let installation = target.split('/').next().unwrap_or_default();
                if let Some(why) = libs.unusable_plugins.get(installation) {
                    diagnostics.push(format!(
                        "step `{}`: `{written}` cannot be used: {why}",
                        step.id
                    ));
                    continue;
                }
                let Some(def) = libs.plugin_gates.get(target) else {
                    diagnostics.push(format!(
                        "step `{}`: `{written}` is not a gate of a plugin installed in this org \
                         (an org admin installs the plugin, with the `resolve_gates` \
                         capability, under the installation name before the `/`)",
                        step.id
                    ));
                    continue;
                };
                let gates = plugin_gate_nodes(
                    step,
                    target,
                    def,
                    level,
                    steps,
                    &exposed,
                    &libs,
                    diagnostics,
                );
                if step.matrix.is_some() {
                    seam.insert(
                        step.id.clone(),
                        gates.iter().map(|g| g.id.clone()).collect(),
                    );
                }
                for gate in gates {
                    out.push(gate);
                    if capped(&out, &format!("step `{}`", step.id), budget, diagnostics) {
                        return out;
                    }
                }
                continue;
            }
        };
        // Cycle: this library is already being expanded on the current path.
        if let Some(pos) = stack.iter().position(|f| f.written == written) {
            let mut path: Vec<&str> = stack[pos..].iter().map(|f| f.written.as_str()).collect();
            path.push(&written);
            diagnostics.push(format!(
                "step `{}`: invoke cycle detected: {}",
                step.id,
                path.join(" -> ")
            ));
            continue;
        }
        // Depth cap: refuse to nest deeper than the backstop.
        if stack.len() >= MAX_INVOKE_DEPTH {
            diagnostics.push(format!(
                "step `{}`: invoke nesting exceeds the depth cap of {MAX_INVOKE_DEPTH} (at `{written}`)",
                step.id
            ));
            continue;
        }
        if src.len() > MAX_SOURCE_BYTES {
            diagnostics.push(format!(
                "step `{}`: {}",
                step.id,
                source_too_large(&format!("library `{label}`"), src.len())
            ));
            continue;
        }
        let (lib, content_hash) = match libs.parse(&written, src) {
            Ok(parsed) => parsed,
            Err(why) => {
                diagnostics.push(format!("step `{}`: library `{label}` {why}", step.id));
                continue;
            }
        };
        // Every invoke target is marked as a library (ADR-0076 §2): inside
        // one, `${{ inputs.* }}` reads the caller's `with:`, which is not what
        // it means in a Pipeline.
        if lib.kind != Some(PipelineKind::Library) {
            diagnostics.push(format!(
                "step `{}`: `{written}` is not a library; add `kind: library` to it",
                step.id
            ));
            continue;
        }
        if !lib.triggers.is_empty() {
            diagnostics.push(format!(
                "step `{}`: library `{label}` has `on:` triggers; a library runs only where it \
                 is invoked",
                step.id
            ));
        }
        // A library is only Steps and their interface. A Pipeline-level field
        // would be dropped when it is inlined, so it is refused instead.
        for (field, set) in [
            ("environment", lib.environment.is_some()),
            ("concurrency", lib.concurrency.is_some()),
            ("services", !lib.services.is_empty()),
            ("budget", lib.budget.is_some()),
            ("retention_profile", lib.retention_profile.is_some()),
            ("display_category", lib.display_category.is_some()),
        ] {
            if set {
                diagnostics.push(format!(
                    "step `{}`: library `{label}` sets `{field}`, which only a Pipeline can \
                     set; set it on the Pipeline that invokes the library",
                    step.id
                ));
            }
        }
        if lib.steps.is_empty() {
            diagnostics.push(format!(
                "step `{}`: library `{label}` has no steps",
                step.id
            ));
            continue;
        }

        // The library's list against its own Steps (ADR 0099 §2).
        diagnostics.extend(
            permissions::check(&lib, kind == OriginKind::Library)
                .into_iter()
                .map(|e| format!("step `{}`: library `{label}`: {e}", step.id)),
        );

        // Inside the library too, no expression reads a secret (ADR 0109).
        diagnostics.extend(
            secret_inputs::reads(&lib)
                .into_iter()
                .map(|e| format!("step `{}`: library `{label}`: {e}", step.id)),
        );

        // The Pipeline's targets for the library's cloud identities (ADR
        // 0105). Those a library writes are refused by its own check.
        if level.library.is_none() {
            diagnostics.extend(permissions::invoke_target_problems(
                step,
                &label,
                kind == OriginKind::Library,
                &lib,
            ));
        }

        // Interface (ADR-0038): validate the caller's `with:` inputs and the
        // library's declared/exposed outputs at compile — explicit over ambient.
        let before_interface = diagnostics.len();
        validate_interface(step, &label, &lib, steps, diagnostics);

        // Bind the library's inputs (ADR-0076): a literal `with:` value or a
        // default, converted to the declared type now; a caller's template,
        // kept as written, rendered in this level's scope when a Step of the
        // library launches. A `with:` template is checked like any template
        // written here.
        let BoundWith {
            bindings,
            late,
            composed,
            caller_view,
            caller_run_steps,
            with_needs,
        } = bind_with(
            step,
            &lib.interface.inputs,
            &format!("library `{label}`"),
            level,
            steps,
            &exposed,
            before_interface,
            diagnostics,
        );
        // A library's invoke `when` is decided at Run creation, in this
        // level's scope (the Pipeline file's is unchanged).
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
        let mut caller = level.scope.clone();
        caller.outputs = caller_view;
        caller.run_steps = caller_run_steps;
        let lib_scope = Scope {
            inputs: ScopeInputs::Bound(bindings),
            outputs: BTreeMap::new(),
            matrix: BTreeMap::new(),
            caller: Some(Box::new(caller)),
            run_steps: BTreeMap::new(),
            run_lists: BTreeMap::new(),
        };

        // Recurse: resolve the library's own invokes first, so `resolved` is a
        // flat list in the library's namespace (ids may already contain `/`).
        // Coordinate-independent, so it runs once even under a matrix.
        stack.push(Frame {
            written: written.clone(),
            label: label.clone(),
            installed: kind == OriginKind::Library,
        });
        let mut resolved = inline_level(
            &lib.steps,
            libs,
            &Level {
                scope: &lib_scope,
                library: Some((&label, &lib.interface.inputs)),
                late: &late,
                composed: &composed,
                run_params: &[],
            },
            stack,
            budget,
            diagnostics,
        );
        stack.pop();
        if budget.stopped {
            return out;
        }
        // The library's own Steps ask for what its list says; a Step of an
        // inner library, which has an origin by now, asked through its own.
        for own in resolved.iter_mut().filter(|s| s.origin.is_empty()) {
            permissions::resolve_requests(&lib, chosen, own);
        }
        // The fields an invoke step carries apply only to non-gate Steps; with
        // none to receive them they would be dropped, so they are refused.
        if resolved.iter().all(StepSpec::is_gate) {
            for (field, set) in [
                ("timeout", step.timeout.is_some()),
                ("resources", step.resources.is_declared()),
                ("placement_profiles", !step.placement_profiles.is_empty()),
            ] {
                if set {
                    diagnostics.push(format!(
                        "step `{}`: `{field}` applies to the Steps an invoke inlines, and \
                         library `{label}` inlines only gates",
                        step.id
                    ));
                }
            }
        }
        // A per-Step map names the library's own Step ids, or one of a
        // matrix Step's coordinates; a key naming none would place nothing,
        // so it is refused. A Step that keeps its own profiles, a gate and a
        // `forge_token` Step take none from it.
        let coordinate_placement = match &step.placement_profiles {
            PlacementProfiles::PerStep(map) => {
                placement_map(step, map, &lib, &resolved, &label, diagnostics)
            }
            PlacementProfiles::List(_) => BTreeMap::new(),
        };
        // This library is the outermost link so far of every Step it
        // inlines: the nested levels already recorded theirs.
        let link = OriginEntry {
            kind,
            name: name.clone(),
            source,
            content_hash,
        };

        // `matrix` × `invoke` (ADR-0038): a matrix on the invoke step fans out N
        // copies of the whole subgraph, once per coordinate. `expand_step` gives
        // the coordinate instances (id `deploy[svc=api]`, `matrix_values` set,
        // `exclude` applied); a step without a matrix yields exactly one instance
        // whose id is the step id — the single-copy path falls out for free.
        let invoke_instances = match libs.expand_step(step) {
            Ok(v) => v,
            Err(msg) => {
                diagnostics.push(msg);
                continue;
            }
        };
        for inv in &invoke_instances {
            // A matrix value can add a bracket to the id.
            if inv.id != step.id && !brackets_pair(&inv.id) {
                diagnostics.push(unpaired_brackets(&inv.id, &place));
            }
            prefixes.insert(format!("{}/", inv.id), step.id.clone());
        }

        let internal: BTreeSet<&str> = resolved.iter().map(|s| s.id.as_str()).collect();
        let needed_inside: BTreeSet<&str> = resolved
            .iter()
            .flat_map(|s| s.needs.0.iter().map(String::as_str))
            .collect();

        // A downstream `needs: [S.id]` fans onto every copy's leaves (exit seam),
        // keyed by the *authored* id since that is all a downstream can name.
        let mut all_leaves: Vec<String> = Vec::new();
        for inv in &invoke_instances {
            let prefix = &inv.id;
            let ns = |id: &str| format!("{prefix}/{id}");
            for ls in &resolved {
                if !needed_inside.contains(ls.id.as_str()) {
                    all_leaves.push(ns(&ls.id));
                }
            }
            for ls in &resolved {
                let mut inst = ls.clone();
                inst.id = ns(&ls.id);
                // This copy's targets, on the invoked library's own Steps: a
                // Step of an inner library has an origin by now.
                if inst.origin.is_empty() {
                    permissions::set_targets(&inv.targets, &mut inst);
                }
                inst.origin.insert(0, link.clone());
                // `deploy: true` on the invoke step, or on the library
                // pipeline, marks every Step it inlines that runs something
                // (ADR-0074 §2); a gate can never carry the mark.
                if (step.deploy || lib.deploy) && !inst.is_gate() {
                    inst.deploy = true;
                }
                carry_invoke_fields(inv, &ls.id, &mut inst);
                // A coordinate key places single instances, applied when
                // the matrix expands; the plain key, if any, is the list.
                let takes = !inst.is_gate()
                    && inst.forge_token.is_none()
                    && ls.placement_profiles.is_empty();
                if let (true, Some(placed), Some(m)) = (
                    takes,
                    coordinate_placement.get(&ls.id),
                    inst.matrix.as_mut(),
                ) {
                    m.placement = placed.clone();
                }
                // Entry seam: a library root inherits the invoke step's upstreams;
                // an internal need is namespaced.
                inst.needs = if ls.needs.0.is_empty() {
                    inv.needs.clone()
                } else {
                    Needs(
                        ls.needs
                            .0
                            .iter()
                            .map(|n| namespace_ref(n, &internal, &ns))
                            .collect(),
                    )
                };
                if let Some(inputs) = &ls.inputs {
                    inst.inputs = Some(
                        inputs
                            .iter()
                            .map(|n| namespace_ref(n, &internal, &ns))
                            .collect(),
                    );
                }
                // The invoke coordinate is recorded on the Step (its id and
                // `matrix_values` show it); a library Step's own coordinate
                // (added later by the main matrix pass) wins on key conflict.
                // A library does not read it: its scope's `matrix` is its own.
                for (k, v) in &inv.matrix_values {
                    inst.matrix_values
                        .entry(k.clone())
                        .or_insert_with(|| v.clone());
                }
                for n in &with_needs {
                    if !inst.needs.0.contains(n) {
                        inst.needs.0.push(n.clone());
                    }
                }
                // The scopes inside the library name its Steps as the library
                // does; from here they are `<invoke>/<id>`. The scope `hops`
                // callers out is this invoke Step's: its `matrix` is this
                // copy's coordinate, and its `when` reads it.
                let hops = inst.origin.len();
                if let Some(scope) = &mut inst.scope {
                    for hop in 0..hops {
                        if let Some(s) = scope.at_mut(hop) {
                            namespace_view(s, &ns);
                        }
                    }
                    if let Some(s) = scope.at_mut(hops) {
                        s.matrix = inv.matrix_values.clone();
                    }
                }
                if let Some(When(w)) = &inv.when {
                    inst.guards.push(Guard {
                        caller_hops: hops,
                        when: w.clone(),
                    });
                }
                out.push(inst);
                if capped(&out, &format!("step `{}`", step.id), budget, diagnostics) {
                    return out;
                }
            }
        }
        seam.insert(step.id.clone(), all_leaves);
    }

    // A Step written here under an invoke's prefix would take the name of
    // a Step the invoke inlines (`app/build` beside invoke `app`), and
    // with it that Step's `needs`, `inputs` and `outputs` reads.
    for s in steps {
        let taken =
            s.id.char_indices()
                .scan(0usize, |depth, (i, c)| {
                    match c {
                        '[' => *depth += 1,
                        ']' => *depth = depth.saturating_sub(1),
                        _ => {}
                    }
                    Some((i, c, *depth))
                })
                .filter(|&(_, c, depth)| c == '/' && depth == 0)
                .find_map(|(i, _, _)| {
                    let prefix = &s.id[..=i];
                    prefixes.get(prefix).map(|invoke| (prefix, invoke))
                });
        if let Some((prefix, invoke)) = taken {
            diagnostics.push(format!(
                "step `{}`{place}: its id starts with `{prefix}`, the name of the Steps that \
                 invoke `{invoke}` inlines; give it another id",
                s.id
            ));
        }
    }

    // A need on an invoke that inlines no Step would vanish (ADR-0095 §2).
    let matrixed: BTreeSet<&str> = steps
        .iter()
        .filter(|s| s.matrix.is_some())
        .map(|s| s.id.as_str())
        .collect();
    diagnostics.extend(needs_on_no_steps(&out, &seam, &matrixed));

    // Second pass: rewrite every reference to an invoke-step id onto its leaves.
    for step in &mut out {
        step.needs = Needs(rewrite_through_seam(&step.needs.0, &seam));
        if let Some(inputs) = &step.inputs {
            step.inputs = Some(rewrite_through_seam(inputs, &seam));
        }
    }

    out
}

/// Whether each `[` in `id` has a `]` after it and each `]` a `[` before it.
fn brackets_pair(id: &str) -> bool {
    let mut depth = 0usize;
    for c in id.chars() {
        match c {
            '[' => depth += 1,
            ']' if depth == 0 => return false,
            ']' => depth -= 1,
            _ => {}
        }
    }
    depth == 0
}

/// The diagnostic for a step id whose brackets do not pair; `place` is
/// ` in library `…`` or empty.
fn unpaired_brackets(id: &str, place: &str) -> String {
    format!(
        "step `{id}`{place}: `[` and `]` in a step id must pair; Scarab reads `[…]` as a matrix \
         coordinate when it splits an inlined Step's name"
    )
}
