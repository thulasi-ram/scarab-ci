//! Checking a Pipeline's `type: file` inputs (ADR-0096): each one's own
//! declaration, the path its file lands at, the triggers that may start a
//! Pipeline that has one, and the Steps whose Cache or `outputs:` would hold
//! the file.

use crate::ir::PipelineIr;
use crate::params::{is_hidden_char, ParamSpec, ParamType, FILE_PARAM_MAX_BYTES, MAX_FILE_INPUTS};
use crate::validate::checks::paths_overlap;

/// The trigger kinds that may start a Pipeline with a file input: a person
/// or a client that can upload the file first. A push, a cron tick or an
/// upstream Run has no file to give.
const FILE_INPUT_TRIGGERS: [&str; 2] = ["manual", "api"];

/// Push a diagnostic for each problem with the Pipeline's file inputs.
pub(crate) fn validate_file_inputs(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    for p in &ir.interface.inputs {
        if p.r#type == ParamType::File {
            check_file_input(p, diagnostics);
        } else if p.path.is_some() || p.max_size.is_some() {
            diagnostics.push(format!(
                "interface: parameter `{}` declares `path:`/`max_size:`, which only a \
                 `type: file` input takes",
                p.name
            ));
        }
    }

    let files: Vec<(&str, &str)> = ir
        .interface
        .inputs
        .iter()
        .filter(|p| p.r#type == ParamType::File)
        .filter_map(|p| Some((p.name.as_str(), p.path.as_deref()?)))
        .collect();
    let Some(first) = ir
        .interface
        .inputs
        .iter()
        .find(|p| p.r#type == ParamType::File)
    else {
        return;
    };
    let declared = ir
        .interface
        .inputs
        .iter()
        .filter(|p| p.r#type == ParamType::File)
        .count();
    if declared > MAX_FILE_INPUTS {
        diagnostics.push(format!(
            "interface: {declared} file inputs, more than the {MAX_FILE_INPUTS} a Pipeline may \
             declare"
        ));
    }

    for kind in ir.triggers.0.keys() {
        if !FILE_INPUT_TRIGGERS.contains(&kind.as_str()) {
            diagnostics.push(format!(
                "trigger `{kind}`: a pipeline with a file input (`{}`) may only start on \
                 `manual` or `api`",
                first.name
            ));
        }
    }

    for (i, (a, pa)) in files.iter().enumerate() {
        for (b, pb) in files.iter().skip(i + 1) {
            if paths_overlap(pa, pb) {
                let at = if pa.len() <= pb.len() { pa } else { pb };
                diagnostics.push(format!(
                    "interface: file inputs `{a}` and `{b}` overlap at `{at}`"
                ));
            }
        }
    }

    // Only a Step written in the Pipeline file gets the file: a library's
    // Steps never do, so their Cache and `outputs:` are the library's own.
    for step in ir.steps.iter().filter(|s| s.written_in_pipeline_file()) {
        for (name, path) in &files {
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

/// The checks on one `type: file` input's own declaration.
fn check_file_input(p: &ParamSpec, diagnostics: &mut Vec<String>) {
    let name = &p.name;
    if !p.required {
        diagnostics.push(format!(
            "interface: file input `{name}` must be required (a file input has no default)"
        ));
    }
    if p.default.is_some() {
        diagnostics.push(format!(
            "interface: file input `{name}` cannot have a `default`"
        ));
    }
    if p.options.is_some() || p.validate.is_some() {
        diagnostics.push(format!(
            "interface: file input `{name}` cannot have `options`/`validate`"
        ));
    }
    if let Some(max) = p.max_size {
        if max == 0 || max > FILE_PARAM_MAX_BYTES {
            diagnostics.push(format!(
                "interface: file input `{name}` `max_size` must be between 1 byte and 10 MiB"
            ));
        }
    }
    match p.path.as_deref() {
        None => diagnostics.push(format!(
            "interface: file input `{name}` needs a `path:`, where the file lands in the \
             Workspace"
        )),
        Some(path) => {
            if let Some(why) = file_path_problem(path) {
                diagnostics.push(format!(
                    "interface: file input `{name}` path `{}` {why}",
                    path.escape_debug()
                ));
            }
        }
    }
}

/// Why `path` cannot be where a file input's file lands, if it cannot. The
/// path is relative to the Workspace root, names one literal file, and stays
/// out of source control state and the Pipeline's own files.
pub(crate) fn file_path_problem(path: &str) -> Option<String> {
    if path.is_empty() {
        return Some("is empty".into());
    }
    if path.starts_with('/') {
        return Some("must be relative to the Workspace root (no leading `/`)".into());
    }
    if path.chars().any(is_hidden_char) {
        return Some("must not contain a control, bidi or zero-width character".into());
    }
    if path.contains('*') {
        return Some("must not contain `*`".into());
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments
        .iter()
        .any(|s| s.is_empty() || *s == "." || *s == "..")
    {
        return Some("must not contain an empty, `.` or `..` segment".into());
    }
    if segments.iter().any(|s| s.eq_ignore_ascii_case(".git")) {
        return Some("must not contain a `.git` segment".into());
    }
    if segments[0].eq_ignore_ascii_case(".scarab") {
        return Some("must not be under `.scarab`".into());
    }
    path_shell_rule(path)
}

/// The shell rule (ADR 0096 §1, owner decision 2026-12-20): a file
/// input's path is a fixed value a Step's `command` may hold, where a shell
/// reads spaces, `;`, `$`, quotes and backticks, and a program reads a
/// word starting with `-` as an option. So each segment holds only letters,
/// digits, `.`, `_`, `+` and `-`, and does not start with `-`.
fn path_shell_rule(path: &str) -> Option<String> {
    for segment in path.split('/') {
        if let Some(c) = segment
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-')))
        {
            // Hidden characters were refused before this rule, so the text
            // shown is the text written.
            return Some(format!(
                "has `{c}` in `{segment}`: each part of the path may hold only letters, \
                 digits, `.`, `_`, `+` and `-`"
            ));
        }
        if segment.starts_with('-') {
            return Some(format!(
                "has a part that starts with `-` (`{segment}`), which a program reads as an \
                 option"
            ));
        }
    }
    None
}
