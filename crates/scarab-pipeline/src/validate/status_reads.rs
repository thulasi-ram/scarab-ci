//! Reads of a Step's status, `${{ run.steps.<id>.status }}` (ADR-0088): each
//! names one Step upstream of the reader, through `needs`, since only those
//! have finished when the reader launches; and no `when:` reads `run`, since
//! a `when:` is decided when the Run is created.

use crate::cel;
use crate::ir::PipelineIr;
use crate::scope::{status_read, BoundValue, Scope, ScopeInputs};
use crate::step::StepSpec;
use crate::validate::checks::split_invoke_prefix;
use std::collections::{BTreeMap, BTreeSet};

/// Why `run.steps.<name>.status` is refused when `name` is a matrix Step's
/// own id. `read` begins the message.
pub(crate) fn matrix_status_read(read: &str, name: &str) -> String {
    format!(
        "{read}, but `{name}` is a matrix Step, which runs as one Step per combination; read \
         one of them, such as `run.steps[\"{name}[<dimension>=<value>]\"].status`"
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

/// One template a compiled Step renders, for [`validate_status_reads`].
struct Written<'a> {
    /// How a message names where it was written: `step `…`: `field``.
    at: String,
    text: &'a str,
    /// The scope its `run.steps` names resolve in; `None` for a Step
    /// written in the Pipeline file with no scope.
    scope: Option<&'a Scope>,
}

/// The templates `t` renders when it launches: its image, command and env
/// values, in its own scope, and each caller's `with:` template bound in its
/// scope chain, in the caller's scope. A `with:` template is named by the
/// invoke Step that wrote it.
fn written(t: &StepSpec) -> Vec<Written<'_>> {
    let own = |field: String, text| Written {
        at: format!("step `{}`: `{field}`", t.id),
        text,
        scope: t.scope.as_ref(),
    };
    let mut out = vec![own("image".to_string(), t.image.as_str())];
    out.extend(
        t.command
            .iter()
            .enumerate()
            .map(|(i, c)| own(format!("command[{i}]"), c.as_str())),
    );
    out.extend(
        t.env
            .iter()
            .enumerate()
            .map(|(i, (_, v))| own(format!("env[{i}][1]"), v.as_str())),
    );
    // Scope `hop` is that of the Steps the invoke `hop` levels out inlines;
    // its bindings were written on that invoke Step, in scope `hop + 1`.
    let mut invoke = match &t.plugin_gate {
        Some(_) => Some(t.id.as_str()),
        None => split_invoke_prefix(&t.id).map(|(p, _)| p),
    };
    for s in t.scope.iter().flat_map(Scope::chain) {
        let (ScopeInputs::Bound(bindings), Some(caller)) = (&s.inputs, s.caller.as_deref()) else {
            continue;
        };
        let by = invoke.unwrap_or(t.id.as_str());
        for (name, b) in bindings {
            if let BoundValue::Template(text) = &b.value {
                out.push(Written {
                    at: format!("step `{by}`: `with.{name}`"),
                    text,
                    scope: Some(caller),
                });
            }
        }
        invoke = invoke.and_then(|i| split_invoke_prefix(i).map(|(p, _)| p));
    }
    out
}

/// Each Step's ancestors through `needs`, as one bit per Step index; `None`
/// when `needs` has a cycle (reported by the cycle check). A need that names
/// no Step is left out (reported as dangling).
fn ancestors(steps: &[StepSpec], index: &BTreeMap<&str, usize>) -> Option<Vec<Vec<u64>>> {
    let n = steps.len();
    let words = n.div_ceil(64);
    let needs: Vec<Vec<usize>> = steps
        .iter()
        .map(|s| {
            s.needs
                .0
                .iter()
                .filter_map(|id| index.get(id.as_str()).copied())
                .collect()
        })
        .collect();
    let mut indegree: Vec<usize> = needs.iter().map(Vec::len).collect();
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, ns) in needs.iter().enumerate() {
        for &j in ns {
            dependents[j].push(i);
        }
    }
    let mut order = Vec::with_capacity(n);
    let mut queue: Vec<usize> = (0..n).filter(|&i| indegree[i] == 0).collect();
    while let Some(i) = queue.pop() {
        order.push(i);
        for &d in &dependents[i] {
            indegree[d] -= 1;
            if indegree[d] == 0 {
                queue.push(d);
            }
        }
    }
    if order.len() < n {
        return None;
    }
    let mut anc = vec![vec![0u64; words]; n];
    for i in order {
        let mut set = vec![0u64; words];
        for &j in &needs[i] {
            set[j / 64] |= 1 << (j % 64);
            for (w, a) in set.iter_mut().zip(&anc[j]) {
                *w |= a;
            }
        }
        anc[i] = set;
    }
    Some(anc)
}

/// Every `${{ run.steps.<id>.status }}` a compiled Step renders names one
/// Step upstream of it: not a matrix Step's own id, which names
/// several, nor an invoke Step's, which names none. A library Step's names
/// resolve through its scope to its library's own Steps. Any other read of
/// `run` is refused, since `run` holds only Step statuses.
pub(crate) fn validate_status_reads(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut push = |d: String, diagnostics: &mut Vec<String>| {
        if seen.insert(d.clone()) {
            diagnostics.push(d);
        }
    };
    let mut index: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, s) in ir.steps.iter().enumerate() {
        index.entry(s.id.as_str()).or_insert(i);
    }
    // Built when the first read needs it.
    let mut anc: Option<Option<Vec<Vec<u64>>>> = None;
    for (ti, t) in ir.steps.iter().enumerate() {
        for w in written(t) {
            if !w.text.contains("run") {
                continue;
            }
            for i in cel::scan_interpolations(w.text).0 {
                let Ok(reads) = cel::reads(w.text[i.inner].trim()) else {
                    continue;
                };
                for r in reads.iter().filter_map(status_read) {
                    let name = match r {
                        Ok(name) => name,
                        Err(e) => {
                            push(format!("{} {e}", w.at), diagnostics);
                            continue;
                        }
                    };
                    let read = format!("{} reads `run.steps.{name}.status`", w.at);
                    let Some(id) = w.scope.map_or(Some(name), |s| s.status_step(name)) else {
                        push(
                            format!("{read}, which names no Step in this Step's scope"),
                            diagnostics,
                        );
                        continue;
                    };
                    let Some(&si) = index.get(id) else {
                        let under = |sep: char| {
                            ir.steps.iter().any(|s| {
                                s.id.strip_prefix(id)
                                    .is_some_and(|rest| rest.starts_with(sep))
                            })
                        };
                        push(
                            if under('[') {
                                matrix_status_read(&read, name)
                            } else if under('/') {
                                invoke_status_read(&read, name, false)
                            } else {
                                format!("{read}, which is not a Step of this Pipeline")
                            },
                            diagnostics,
                        );
                        continue;
                    };
                    let anc = anc.get_or_insert_with(|| ancestors(&ir.steps, &index));
                    // With a cycle in `needs`, upstream has no meaning; the
                    // cycle is reported instead.
                    let Some(anc) = anc else { continue };
                    if anc[ti][si / 64] & (1 << (si % 64)) == 0 {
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
    let reads_run = |expr: &str| {
        expr.contains("run") && cel::reads(expr).is_ok_and(|r| r.iter().any(|r| r.var == "run"))
    };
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
