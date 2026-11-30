//! Lint findings: templates in scripts, image pins, and other warnings the
//! Pipeline check reports with a severity.

use crate::ir::{is_clone_library, PipelineIr};
use crate::scope::{BoundValue, ScopeInputs, ValueSource};
use crate::validate::checks::{secret_env_warnings, split_invoke_prefix};
use crate::{cel, scope};
use std::collections::{BTreeMap, BTreeSet};

/// Validate a compiled [`PipelineIr`], returning **all** discovered problems at
/// once. Checks: unique step ids, no unexpanded matrix (a compile-invariant),
/// `needs` resolve to real steps, and the `needs` graph is acyclic.
/// Non-fatal lint diagnostics over a compiled pipeline (ADR-0045) — the rules
/// behind `scarab lint`, also surfaced (as warnings, never failures) wherever
/// a pipeline compiles. First rule: a `push`/`pull_request` pipeline with no
/// checkout almost certainly forgot its source; some triggered pipelines
/// legitimately need none, hence a lint and not a hard error. A checkout is a
/// Step inlined from the clone library ([`is_clone_library`]). Repo-less
/// triggers (`cron`, `upstream`, …) never warn. Second rule: a Step inlined
/// from a library runs an image pinned only by tag (ADR-0076 §2). Third: a
/// command reads a file-only secret as `$NAME` ([`secret_env_warnings`]).
pub fn lint(ir: &PipelineIr) -> Vec<String> {
    let mut warnings = Vec::new();
    let source_triggered = ir
        .triggers
        .0
        .keys()
        .any(|k| k == "push" || k == "pull_request");
    let has_checkout = ir
        .steps
        .iter()
        .any(|s| s.origin.iter().any(is_clone_library));
    if source_triggered && !has_checkout {
        warnings.push(
            "pipeline triggers on push/pull_request but does not check out the repository — \
             its steps will run without source; add `- { id: checkout, invoke: \
             lib:scarab-ci::source::clone }` and depend on it via `needs`"
                .to_string(),
        );
    }
    // A `${{ … }}` in a shell script (ADR-0076): the value becomes code.
    warnings.extend(
        script_templates(ir)
            .into_iter()
            .filter(|(severity, _)| *severity == Severity::Warning)
            .map(|(_, finding)| finding),
    );
    // A script that reads a secret as `$NAME` when the secret is a file only.
    warnings.extend(secret_env_warnings(ir));
    // A library pins the images it runs by digest (ADR-0076 §2). One warning
    // per library and image, however many Steps or matrix legs use it.
    let mut seen: BTreeSet<(&str, &str)> = BTreeSet::new();
    for step in &ir.steps {
        let Some(lib) = step.origin.last() else {
            continue;
        };
        let images = std::iter::once(step.image.as_str())
            .chain(step.services.iter().map(|svc| svc.image.as_str()));
        for image in images {
            // Empty (a gate) or computed at launch: nothing
            // to check here.
            if image.is_empty() || image.contains("${{") || image.contains("@sha256:") {
                continue;
            }
            if seen.insert((lib.name.as_str(), image)) {
                warnings.push(format!(
                    "library `{}` runs image `{image}` pinned only by tag (step `{}`); pin it \
                     by digest (`{image}@sha256:…`) so the library runs the same image every \
                     time",
                    lib.name, step.id
                ));
            }
        }
    }
    warnings
}

/// How the Pipeline check reports a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// A lint warning; the Pipeline still compiles.
    Warning,
    /// A compile error.
    Error,
}

/// What the Pipeline check does about a `${{ … }}` in a script, by where the
/// value comes from: the Pipeline's own value is a warning, a value from
/// outside is an error.
pub fn script_template_severity(source: ValueSource) -> Severity {
    match source {
        ValueSource::Pipeline => Severity::Warning,
        ValueSource::Outside => Severity::Error,
    }
}

/// The last path segment of a program: `sh` for `/bin/sh`.
fn basename(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

/// The index of the program a command runs once the wrappers in front of it
/// are skipped: `env` (with its options and `NAME=value` arguments),
/// `busybox`, `timeout` (with its duration), `nice`, `nohup`, `stdbuf`,
/// `setsid`, `sudo` and `exec`, each with its options and their arguments.
fn skip_wrappers(command: &[String]) -> usize {
    let mut i = 0;
    while let Some(program) = command.get(i) {
        // The options that take the next argument, whether `NAME=value`
        // arguments may follow, and how many operands come before the
        // program the wrapper runs.
        let (takes_arg, assigns, operands): (&[&str], bool, usize) = match basename(program) {
            "env" => (
                &["-u", "-C", "-S", "--unset", "--chdir", "--split-string"],
                true,
                0,
            ),
            "sudo" => (
                &[
                    "-u",
                    "-g",
                    "-h",
                    "-p",
                    "-C",
                    "-D",
                    "-r",
                    "-t",
                    "-U",
                    "-T",
                    "-R",
                    "--user",
                    "--group",
                    "--host",
                    "--prompt",
                    "--close-from",
                    "--chdir",
                    "--role",
                    "--type",
                    "--other-user",
                    "--command-timeout",
                    "--chroot",
                ],
                true,
                0,
            ),
            "timeout" => (&["-s", "-k", "--signal", "--kill-after"], false, 1),
            "nice" => (&["-n", "--adjustment"], false, 0),
            "stdbuf" => (
                &["-i", "-o", "-e", "--input", "--output", "--error"],
                false,
                0,
            ),
            "exec" => (&["-a"], false, 0),
            "busybox" | "nohup" | "setsid" => (&[], false, 0),
            _ => return i,
        };
        i += 1;
        while let Some(arg) = command.get(i) {
            let arg = arg.as_str();
            if arg == "--" {
                i += 1;
                break;
            }
            if arg.starts_with('-') {
                i += if takes_arg.contains(&arg) { 2 } else { 1 };
            } else if assigns && arg.contains('=') {
                i += 1;
            } else {
                break;
            }
        }
        while assigns
            && command
                .get(i)
                .is_some_and(|a| a.contains('=') && !a.starts_with('-'))
        {
            i += 1;
        }
        i += operands;
    }
    i
}

/// The index of the script in a shell command (`sh`, `bash`, `dash`, ...):
/// the first argument after the options when one of them holds `c` (`-c`,
/// `-ec`, `-c -e`). `-o`, `-O`, `--rcfile` and `--init-file` take an
/// argument; an argument that is not an option, without `-c`, is a script
/// file.
fn shell_script(command: &[String], start: usize) -> Option<usize> {
    let mut has_c = false;
    let mut i = start;
    while let Some(arg) = command.get(i) {
        let arg = arg.as_str();
        match arg {
            "--" | "-" => {
                i += 1;
                break;
            }
            "--rcfile" | "--init-file" => i += 2,
            _ if arg.starts_with("--") => i += 1,
            _ if arg.len() > 1 && (arg.starts_with('-') || arg.starts_with('+')) => {
                let flags = &arg[1..];
                has_c |= flags.contains('c');
                // Each `o` or `O` in a group takes the next argument.
                i += 1 + flags.chars().filter(|c| matches!(c, 'o' | 'O')).count();
            }
            _ => break,
        }
    }
    (has_c && i < command.len()).then_some(i)
}

/// How an interpreter that is not a shell takes a script on its command
/// line (`python -c`, `node -e`, `perl -e`, `ruby -e`).
struct ScriptFlags {
    /// The short options whose argument is the script.
    script: &'static [char],
    /// Long options whose argument is the script (`--eval`), next or after
    /// `=`.
    long_script: &'static [&'static str],
    /// Short options that take an argument: the rest of their group, or the
    /// next argument when the group ends with them.
    takes_arg: &'static [char],
    /// Long options that take the next argument.
    long_takes_arg: &'static [&'static str],
    /// Short options after which no script follows (`python -m`).
    stop: &'static [char],
    /// Whether a short option's argument may be written in its own group
    /// (`python -c'…'`). `node` reads none so: `-pe` is `-p -e`, and the
    /// script is the next argument.
    attached: bool,
}

const PYTHON: ScriptFlags = ScriptFlags {
    script: &['c'],
    long_script: &[],
    takes_arg: &['W', 'X'],
    long_takes_arg: &[],
    stop: &['m'],
    attached: true,
};

const NODE: ScriptFlags = ScriptFlags {
    script: &['e', 'p'],
    long_script: &["--eval", "--print"],
    takes_arg: &['r', 'C'],
    long_takes_arg: &[
        "--require",
        "--conditions",
        "--import",
        "--loader",
        "--experimental-loader",
    ],
    stop: &[],
    attached: false,
};

const PERL: ScriptFlags = ScriptFlags {
    script: &['e', 'E'],
    long_script: &[],
    takes_arg: &['I', 'M', 'm', 'i', 'x', 'd', 'D'],
    long_takes_arg: &[],
    stop: &[],
    attached: true,
};

const RUBY: ScriptFlags = ScriptFlags {
    script: &['e'],
    long_script: &[],
    takes_arg: &['I', 'r', 'C', 'E', 'F', 'x', 'K', 'W', 'T', '0'],
    long_takes_arg: &[],
    stop: &[],
    attached: true,
};

/// The index of the script in an interpreter's command (see
/// [`ScriptFlags`]). A script written in the same argument as its option
/// (`python -c'…'`, `node --eval=…`) is that argument. An argument that is
/// not an option is a script file.
fn flag_script(command: &[String], start: usize, flags: &ScriptFlags) -> Option<usize> {
    let next = |i: usize| (i + 1 < command.len()).then_some(i + 1);
    let mut i = start;
    while let Some(arg) = command.get(i) {
        let arg = arg.as_str();
        if arg == "-" || arg == "--" || !arg.starts_with('-') {
            return None;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or(long);
            let name = &arg[..2 + name.len()];
            if flags.long_script.contains(&name) {
                return if long.contains('=') { Some(i) } else { next(i) };
            }
            i += if !long.contains('=') && flags.long_takes_arg.contains(&name) {
                2
            } else {
                1
            };
            continue;
        }
        let group = &arg[1..];
        let mut skip = 1;
        for (at, c) in group.char_indices() {
            let rest = &group[at + c.len_utf8()..];
            if flags.stop.contains(&c) {
                return None;
            }
            if flags.script.contains(&c) {
                return if rest.is_empty() || !flags.attached {
                    next(i)
                } else {
                    Some(i)
                };
            }
            if flags.takes_arg.contains(&c) {
                if rest.is_empty() {
                    skip = 2;
                }
                break;
            }
        }
        i += skip;
    }
    None
}

/// The index of the script in a Step's command, after any wrappers: what a
/// shell reads with `-c`, `python -c`, `node -e`/`-p`, `perl -e`/`-E` and
/// `ruby -e` run. The interpreter is named by name or path (`/bin/sh`,
/// `python3.12`).
fn script_arg(command: &[String]) -> Option<(usize, &str)> {
    let at = skip_wrappers(command);
    let program = basename(command.get(at)?);
    let start = at + 1;
    let found = match program {
        "sh" | "bash" | "dash" | "zsh" | "ash" | "ksh" | "mksh" | "yash" | "busybox-sh" => {
            shell_script(command, start)
        }
        "node" | "nodejs" => flag_script(command, start, &NODE),
        "perl" => flag_script(command, start, &PERL),
        "ruby" => flag_script(command, start, &RUBY),
        _ if program
            .strip_prefix("python")
            .is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.')) =>
        {
            flag_script(command, start, &PYTHON)
        }
        _ => None,
    }?;
    Some((found, program))
}

/// Each `${{ … }}` in a script a Step runs (ADR-0076), with its severity: the
/// rendered value is pasted into the script, so a value that holds `"; curl
/// …` runs. One finding per script text, at the severity of the value from
/// furthest outside that any Step running it reads.
pub(crate) fn script_templates(ir: &PipelineIr) -> Vec<(Severity, String)> {
    // Script text -> the finding, so a library Step inlined twice reports
    // once, at the severity of its worse caller.
    let mut found: Vec<(Severity, String)> = Vec::new();
    let mut index: BTreeMap<&str, usize> = BTreeMap::new();
    for step in &ir.steps {
        let Some((at, program)) = script_arg(&step.command) else {
            continue;
        };
        let script = step.command[at].as_str();
        let (spans, _) = cel::scan_interpolations(script);
        if spans.is_empty() {
            continue;
        }
        let sources = scope::InputSources::of(step.scope.as_ref(), &ir.interface.inputs);
        let each: Vec<(ValueSource, &str)> = spans
            .iter()
            .map(|i| {
                (
                    sources
                        .of_expr(script[i.inner.clone()].trim())
                        .value_source(),
                    &script[i.outer.clone()],
                )
            })
            .collect();
        let source = each
            .iter()
            .map(|(s, _)| *s)
            .max()
            .unwrap_or(ValueSource::Pipeline);
        let severity = script_template_severity(source);
        // The template named is the first one from as far outside.
        let shown = each
            .iter()
            .find(|(s, _)| *s == source)
            .map(|(_, t)| *t)
            .unwrap_or_default();
        let why = match source {
            ValueSource::Pipeline => "so the value becomes part of the script".to_string(),
            ValueSource::Outside => "which reads a value from outside the Pipeline (a Run \
                                     parameter, a Step's results or an event field), so that \
                                     value would run as part of the script"
                .to_string(),
        };
        let finding = format!(
            "step `{}`: `command[{at}]` is a script that `{program}` runs, with `{shown}` in it, \
             {why}; pass it in `env:` (`env: [[VALUE, \"{shown}\"]]`) and read it from the \
             environment (\"$VALUE\" in a shell script)",
            step.id
        );
        match index.get(script) {
            Some(&k) if found[k].0 >= severity => {}
            Some(&k) => found[k] = (severity, finding),
            None => {
                index.insert(script, found.len());
                found.push((severity, finding));
            }
        }
    }
    found
}

/// Each `${{ … }}` in a Step's `command` that reads free text from outside
/// the Pipeline (ADR-0076, 2026-10-30): a value that is not a `choice`,
/// boolean or number input, nor an `event` field of a fixed shape
/// ([`event::FIXED`]). The launch refuses it (see [`render`]); this
/// says so when the Pipeline compiles, naming the Step and the argument, and
/// for a library Step, the library and the caller's `with:` that binds the
/// input. One finding per template and caller, however many matrix legs or
/// Steps share it.
pub(crate) fn command_values(ir: &PipelineIr) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut seen: BTreeSet<(String, usize, String)> = BTreeSet::new();
    for step in &ir.steps {
        if step.command.iter().all(|c| !c.contains("${{")) {
            continue;
        }
        let sources = scope::InputSources::of(step.scope.as_ref(), &ir.interface.inputs);
        for (index, arg) in step.command.iter().enumerate() {
            let (spans, _) = cel::scan_interpolations(arg);
            for i in spans {
                let expr = arg[i.inner.clone()].trim();
                if sources.of_expr(expr) != scope::Source::Free {
                    continue;
                }
                let shown = &arg[i.outer.clone()];
                // For a library Step: the input the caller binds to free text.
                let bound = step.scope.as_ref().and_then(|sc| {
                    let ScopeInputs::Bound(bindings) = &sc.inputs else {
                        return None;
                    };
                    cel::reads(expr).ok()?.into_iter().find_map(|r| {
                        let name = r.first.filter(|_| r.var == "inputs")?;
                        match &bindings.get(&name)?.value {
                            BoundValue::Template(t)
                                if sources.input(&name) == scope::Source::Free =>
                            {
                                Some((name, t.clone()))
                            }
                            _ => None,
                        }
                    })
                });
                let (at, caller) = match (&bound, step.origin.last()) {
                    (Some((name, template)), Some(lib)) => {
                        let (invoke, own) = split_invoke_prefix(&step.id).unwrap_or(("", &step.id));
                        (
                            format!("library `{}`, step `{own}`", lib.name),
                            format!(", which step `{invoke}` binds with `with.{name}: {template}`",),
                        )
                    }
                    _ => (format!("step `{}`", step.id), String::new()),
                };
                // Matrix legs share a finding: the key leaves out each `[…]`.
                if !seen.insert((without_legs(&at) + &caller, index, shown.to_string())) {
                    continue;
                }
                found.push(format!(
                    "{at}: `command[{index}]` reads `{shown}`{caller}, a value from outside the \
                     Pipeline that is not of a fixed shape (a `choice`, boolean or number input, \
                     or `event.sha`, `event.number`, `event.issue`, `event.fork` or \
                     `event.kind`); Scarab puts no such value into a command. Pass it in `env:` \
                     (`env: [[VALUE, \"{shown}\"]]`) \
                     and read it from the environment (`\"$VALUE\"` in a shell script)"
                ));
            }
        }
    }
    found
}

/// `text` without its `[…]` parts: a matrix leg's id as its Step's.
fn without_legs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}
