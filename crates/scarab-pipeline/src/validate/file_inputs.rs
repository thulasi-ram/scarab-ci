//! Checking `type: file` inputs (ADR-0096): each one's own declaration, in
//! the Pipeline or a library, the path its file lands at, the triggers that
//! may start a Pipeline that has one, the Steps whose Cache or `outputs:`
//! would hold the file, and a library input's limit on its size.

use std::collections::BTreeSet;

use crate::ir::PipelineIr;
use crate::params::{
    file_path_problem, ParamSpec, FILE_PARAM_MAX_BYTES, MAX_FILE_INPUTS, MAX_FILE_PLACEMENTS,
};
use crate::scope::{file_bindings, reads_run_inputs, FilePlacement};
use crate::validate::checks::paths_overlap;

/// The trigger kinds that may start a Pipeline with a file or a secret input:
/// a person or a client that can give one. A push, a cron tick or an upstream
/// Run has none to give.
pub(super) const ASKING_TRIGGERS: [&str; 2] = ["manual", "api"];

/// Push a diagnostic for each problem with the Pipeline's file inputs.
pub(crate) fn validate_file_inputs(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    check_file_declarations(&ir.interface.inputs, "interface", diagnostics);

    let files: Vec<(&str, &str)> = ir
        .interface
        .inputs
        .iter()
        .filter(|p| p.is_workspace_file())
        .filter_map(|p| Some((p.name.as_str(), p.path.as_deref()?)))
        .collect();
    let Some(first) = ir.interface.inputs.iter().find(|p| p.is_workspace_file()) else {
        return;
    };
    let declared = ir
        .interface
        .inputs
        .iter()
        .filter(|p| p.is_workspace_file())
        .count();
    if declared > MAX_FILE_INPUTS {
        diagnostics.push(format!(
            "interface: {declared} file inputs, more than the {MAX_FILE_INPUTS} a Pipeline may \
             declare"
        ));
    }
    let placed = ir.file_placements().len();
    if placed > MAX_FILE_PLACEMENTS {
        diagnostics.push(format!(
            "interface: file inputs land at {placed} paths, more than the \
             {MAX_FILE_PLACEMENTS} a Run stores; each library file input adds its path"
        ));
    }

    for kind in ir.triggers.0.keys() {
        if !ASKING_TRIGGERS.contains(&kind.as_str()) {
            diagnostics.push(format!(
                "trigger `{kind}`: a pipeline with a file input (`{}`) may only start on \
                 `manual` or `api`",
                first.name
            ));
        }
    }

    // Each Step's Cache and `outputs:` must stay clear of the files it
    // receives: a Step written in the Pipeline file gets every file input at
    // its declared path; a library Step gets the files its own `with:` binds,
    // at the library's paths.
    let mut limits_seen: BTreeSet<(String, String, u64)> = BTreeSet::new();
    for step in ir.steps.iter().filter(|s| !s.is_gate()) {
        let received: Vec<(&str, &str)> = if reads_run_inputs(step.scope.as_ref()) {
            files.clone()
        } else {
            let bound = step.scope.as_ref().map(file_bindings).unwrap_or_default();
            for (name, placement) in &bound {
                check_library_limit(ir, &step.id, name, placement, &mut limits_seen, diagnostics);
            }
            bound.into_iter().map(|(n, p)| (n, p.path())).collect()
        };
        for (name, path) in &received {
            for dir in step.cache.iter().flat_map(|c| &c.dirs) {
                if paths_overlap(dir, path) {
                    diagnostics.push(format!(
                        "step `{}`: cache dir `{dir}` overlaps file input `{name}` (`{path}`); \
                         a Run with a file input saves no Cache, and a cached folder must not \
                         hold the file",
                        step.id
                    ));
                }
            }
            for out in step.outputs.iter().flatten() {
                if paths_overlap(out, path) {
                    diagnostics.push(format!(
                        "step `{}`: output `{out}` overlaps file input `{name}` (`{path}`)",
                        step.id
                    ));
                }
            }
        }
    }
}

/// A library file input that takes at most `max_size` bytes must not be
/// bound to a Run file input that allows more: the dispatch checks only the
/// Run input's limit, so that limit must already hold for the library.
/// Reported once for each library input, Run input and limit.
fn check_library_limit(
    ir: &PipelineIr,
    step: &str,
    name: &str,
    placement: &FilePlacement,
    seen: &mut BTreeSet<(String, String, u64)>,
    diagnostics: &mut Vec<String>,
) {
    let Some(limit) = placement.max_size() else {
        return;
    };
    let x = placement.input();
    let Some(run_input) = ir.interface.inputs.iter().find(|p| p.name == x) else {
        return;
    };
    let allows = run_input.max_size.unwrap_or(FILE_PARAM_MAX_BYTES);
    if allows > limit && seen.insert((name.to_string(), x.to_string(), limit)) {
        diagnostics.push(format!(
            "step `{step}`: library input `{name}` takes at most {limit} bytes, and file input \
             `{x}` allows {allows} bytes; set `max_size` of `{x}` to at most {limit} bytes"
        ));
    }
}

/// The checks on the file inputs among `inputs`, declared by `what`
/// (`interface` for the Pipeline, ``library `<key>` `` for a library): each
/// one's own declaration, `path:`/`max_size:` on no other input, and no two
/// paths that overlap.
pub(crate) fn check_file_declarations(
    inputs: &[ParamSpec],
    what: &str,
    diagnostics: &mut Vec<String>,
) {
    for p in inputs {
        if p.is_workspace_file() {
            check_file_input(p, what, diagnostics);
        } else if p.secret {
            // validate/secret_inputs.rs says what a secret one takes.
        } else if p.path.is_some() || p.max_size.is_some() {
            diagnostics.push(format!(
                "{what}: parameter `{}` declares `path:`/`max_size:`, which only a \
                 `type: file` input takes",
                p.name
            ));
        }
    }
    let files: Vec<(&str, &str)> = inputs
        .iter()
        .filter(|p| p.is_workspace_file())
        .filter_map(|p| Some((p.name.as_str(), p.path.as_deref()?)))
        .collect();
    for (i, (a, pa)) in files.iter().enumerate() {
        for (b, pb) in files.iter().skip(i + 1) {
            if paths_overlap(pa, pb) {
                let at = if pa.len() <= pb.len() { pa } else { pb };
                diagnostics.push(format!(
                    "{what}: file inputs `{a}` and `{b}` overlap at `{at}`"
                ));
            }
        }
    }
}

/// The checks on one `type: file` input's own declaration.
fn check_file_input(p: &ParamSpec, what: &str, diagnostics: &mut Vec<String>) {
    let name = &p.name;
    if !p.required {
        diagnostics.push(format!(
            "{what}: file input `{name}` must be required (a file input has no default)"
        ));
    }
    if p.default.is_some() {
        diagnostics.push(format!(
            "{what}: file input `{name}` cannot have a `default`"
        ));
    }
    if p.options.is_some() || p.validate.is_some() {
        diagnostics.push(format!(
            "{what}: file input `{name}` cannot have `options`/`validate`"
        ));
    }
    if let Some(max) = p.max_size {
        if max == 0 || max > FILE_PARAM_MAX_BYTES {
            diagnostics.push(format!(
                "{what}: file input `{name}` `max_size` must be between 1 byte and 10 MiB"
            ));
        }
    }
    match p.path.as_deref() {
        None => diagnostics.push(format!(
            "{what}: file input `{name}` needs a `path:`, where the file lands in the \
             Workspace"
        )),
        Some(path) => {
            if let Some(why) = file_path_problem(path) {
                diagnostics.push(format!(
                    "{what}: file input `{name}` path `{}` {why}",
                    path.escape_debug()
                ));
            }
        }
    }
}
