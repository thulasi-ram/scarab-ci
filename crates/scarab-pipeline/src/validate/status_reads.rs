//! Reads of a Step's status, `${{ run.steps.<id>.status }}` (ADR-0088): each
//! names one Step upstream of the reader, through `needs`, since only those
//! have finished when the reader launches; and no `when:` reads `run`, since
//! a `when:` is decided when the Run is created.

use crate::cel;
use crate::ir::PipelineIr;
use crate::scope::status_read;
use crate::step::StepSpec;
use crate::validate::checks::{split_invoke_prefix, templates_of};
use std::collections::{BTreeMap, BTreeSet};

/// Why a read of `run.steps.<name>.<field>` is refused when `name` is a
/// matrix Step, which reads as the list of its legs (ADR-0095 §1). `read`
/// begins the message.
pub(crate) fn matrix_status_read(read: &str, name: &str, field: &str) -> String {
    format!(
        "{read}, but `{name}` is a matrix Step, so `run.steps.{name}` is a list of its legs, \
         each `{{matrix, status}}`; read `run.steps.{name}.map(i, i.{field})`, \
         `run.steps.{name}.all(i, i.status == 'succeeded')`, or one leg by its id, \
         `run.steps[\"{name}[<dimension>=<value>]\"].status`"
    )
}

/// Why `run.steps.<name>.status` is refused when `name` is an invoke
/// Step's id. `read` begins the message. A Step of the Pipeline file can
/// read one of the Steps the invoke inlines, by its compiled id; a library
/// Step reads only its own library's Steps, so `in_library` leaves that out.
pub(crate) fn invoke_status_read(read: &str, name: &str, in_library: bool) -> String {
    let what = format!("{read}, but `{name}` is an invoke step, which has no status of its own");
    if in_library {
        format!(
            "{what}; a library reads the status of its own Steps only, not of the Steps an \
             invoke inlines"
        )
    } else {
        format!(
            "{what}; read the status of one of the Steps it inlines, such as \
             `run.steps[\"{name}/<step>\"].status`"
        )
    }
}

/// Whether a CEL expression reads the root `run`.
pub(crate) fn reads_run(expr: &str) -> bool {
    expr.contains("run") && cel::reads(expr).is_ok_and(|r| r.iter().any(|r| r.var == "run"))
}

/// The Steps upstream of `t` through `needs`, directly or through other
/// Steps. A need that names no Step is left out (reported as dangling).
fn upstream_of<'a>(t: &'a StepSpec, by_id: &BTreeMap<&str, &'a StepSpec>) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::new();
    let mut next: Vec<&str> = t.needs.0.iter().map(String::as_str).collect();
    while let Some(id) = next.pop() {
        if let Some(s) = by_id.get(id) {
            if seen.insert(s.id.as_str()) {
                next.extend(s.needs.0.iter().map(String::as_str));
            }
        }
    }
    seen
}

/// Every `${{ run.steps.<id>.status }}` a compiled Step renders names one
/// Step upstream of it, not an invoke Step's id, which names none. A
/// library Step's names resolve through its scope to its library's own
/// Steps. A matrix Step's own id reads as the list of its legs (ADR-0095
/// §1), every leg of which is upstream; a field of the list is refused. Any other
/// read of `run` is refused, since `run` holds only Step statuses.
pub(crate) fn validate_status_reads(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut push = |d: String, diagnostics: &mut Vec<String>| {
        if seen.insert(d.clone()) {
            diagnostics.push(d);
        }
    };
    let mut by_id: BTreeMap<&str, &StepSpec> = BTreeMap::new();
    for s in &ir.steps {
        by_id.entry(s.id.as_str()).or_insert(s);
    }
    for t in &ir.steps {
        // Built when the first read needs it.
        let mut upstream: Option<BTreeSet<&str>> = None;
        for w in templates_of(t) {
            if !w.text.contains("run") {
                continue;
            }
            let at = format!("step `{}`: `{}`", w.by, w.field);
            for expr in w.exprs() {
                let Ok(reads) = cel::reads(expr) else {
                    continue;
                };
                for r in reads.iter().filter(|r| r.var == "run") {
                    // A matrix Step read as the list of its legs.
                    let list = match (r.first.as_deref(), r.second.as_deref(), w.scope) {
                        (Some("steps"), Some(name), Some(scope)) => {
                            scope.run_lists.get(name).map(|legs| (name, legs))
                        }
                        _ => None,
                    };
                    if let Some((name, legs)) = list {
                        if let Some(field) = r.third.as_deref() {
                            let read = format!("{at} reads `run.steps.{name}.{field}`");
                            push(matrix_status_read(&read, name, field), diagnostics);
                            continue;
                        }
                        // Every leg: a list with a leg that has not
                        // finished would read as missing it.
                        let upstream = upstream.get_or_insert_with(|| upstream_of(t, &by_id));
                        if !legs.iter().all(|leg| upstream.contains(leg.step.as_str())) {
                            push(
                                format!(
                                    "{at} reads `run.steps.{name}`, but not every leg of \
                                     `{name}` is upstream of step `{}`; a Step reads only the \
                                     status of the Steps it needs, directly or through other \
                                     Steps, since only those have finished when it launches; \
                                     write `needs: [{name}]`, or read one leg by its id, \
                                     `run.steps[\"{name}[<dimension>=<value>]\"].status`",
                                    t.id
                                ),
                                diagnostics,
                            );
                        }
                        continue;
                    }
                    let Some(read) = status_read(r) else {
                        continue;
                    };
                    let name = match read {
                        Ok(name) => name,
                        Err(e) => {
                            push(format!("{at} {e}"), diagnostics);
                            continue;
                        }
                    };
                    let read = format!("{at} reads `run.steps.{name}.status`");
                    let Some(id) = w.scope.map_or(Some(name), |s| s.status_step(name)) else {
                        push(
                            format!("{read}, which names no Step in this Step's scope"),
                            diagnostics,
                        );
                        continue;
                    };
                    if !by_id.contains_key(id) {
                        let under = |sep: char| {
                            ir.steps.iter().any(|s| {
                                s.id.strip_prefix(id)
                                    .is_some_and(|rest| rest.starts_with(sep))
                            })
                        };
                        push(
                            if under('[') {
                                matrix_status_read(&read, name, "status")
                            } else if under('/') {
                                invoke_status_read(&read, name, false)
                            } else {
                                format!("{read}, which is not a Step of this Pipeline")
                            },
                            diagnostics,
                        );
                        continue;
                    }
                    let upstream = upstream.get_or_insert_with(|| upstream_of(t, &by_id));
                    if !upstream.contains(id) {
                        push(
                            format!(
                                "{read}, but `{name}` is not upstream of step `{}`; a Step reads \
                                 only the status of the Steps it needs, directly or through \
                                 other Steps, since only those have finished when it launches",
                                t.id
                            ),
                            diagnostics,
                        );
                    }
                }
            }
        }
    }
}

/// No `when:` reads `run`: a Step's `when`, the `when` of each
/// invoke Step it was inlined through, and a trigger's `when` are decided
/// before any Step has run.
pub(crate) fn refuse_status_in_guards(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    let why = "a `when:` is decided when the Run is created, before any Step has run, so it \
               cannot read a Step's status";
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (kind, filter) in &ir.triggers.0 {
        if filter.when.as_deref().is_some_and(reads_run) {
            diagnostics.push(format!(
                "trigger `{kind}`: `when` reads `run`; a trigger's `when:` is decided before the \
                 Run is created"
            ));
        }
    }
    for t in &ir.steps {
        if t.when.as_ref().is_some_and(|w| reads_run(&w.0)) {
            diagnostics.push(format!("step `{}`: `when` reads `run`; {why}", t.id));
        }
        for g in t.guards.iter().filter(|g| g.caller_hops > 0) {
            if !reads_run(&g.when) {
                continue;
            }
            // The invoke Step `caller_hops` levels out wrote it.
            let mut by = t.id.as_str();
            for _ in 0..g.caller_hops {
                by = split_invoke_prefix(by).map_or(by, |(p, _)| p);
            }
            let d = format!("step `{by}`: `when` reads `run`; {why}");
            if seen.insert(d.clone()) {
                diagnostics.push(d);
            }
        }
    }
}
