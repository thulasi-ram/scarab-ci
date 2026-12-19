//! What a gate's `approve_when` may read through `outputs` (ADR-0095 §3),
//! beyond the names every template's reads must resolve to
//! ([`validate_output_reads`](crate::validate::checks::validate_output_reads)).
//!
//! A gate approves only from Steps that succeeded, and a Result nobody
//! published reads as `{}`. That holds only when a Step that succeeded has
//! every Result the condition reads, so each read must be of a Result the
//! Step declares in `results:`, which must arrive. And it holds only when
//! the condition cannot ask whether a Result is missing, so a list of a
//! matrix Step's instances, through `outputs` or `run.steps`, is read only
//! in the forms [`list_forms::list_uses`] allows. A read through an input that a caller's `with:` binds to a
//! template over `outputs` counts as a read of the condition
//! ([`condition_exprs`]). `skip_when` and the other templates keep the open
//! map: a Step that declares nothing publishes any name.

use crate::cel;
use crate::ir::PipelineIr;
use crate::scope::{condition_exprs, OutputSource, ScopeInputs};
use crate::step::StepSpec;
use crate::validate::approve_when::condition_of;
use crate::validate::checks::declared_results;
use crate::validate::list_forms;
use std::collections::{BTreeMap, BTreeSet};

/// Each read an `approve_when` makes through `outputs`, its own and through
/// a caller's `with:`, is of Results its Step declares, and of a matrix
/// Step's list only in the allowed forms.
///
/// - A plain need, or an instance read by id: every read of its Results
///   (`outputs.scan.vulns`, `size(outputs.scan)`) needs `results:`. A
///   Step's status is read through `run.steps`, which needs none.
/// - A list of instances: `results:` only when an entry's Result is read;
///   `size(...)`, `<e>.status` and `<e>.matrix.<dimension>` need none.
/// - An invoke's exposed output `<out>`: the Result `<out>` of one of its
///   library's Steps, which must declare it.
/// - A plugin gate's declared outputs count: its plugin's release must
///   return every one, and nothing else passes a plugin gate.
pub(crate) fn validate_declared_reads(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    let declared = declared_results(ir);
    let steps: BTreeMap<&str, &StepSpec> = ir.steps.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for gate in &ir.steps {
        let Some(expr) = condition_of(gate) else {
            continue;
        };
        // A matrix gate's copies are reported once, by the id written.
        let by = match (gate.matrix_values.is_empty(), gate.id.ends_with(']')) {
            (false, true) => gate
                .id
                .rfind('[')
                .map_or(gate.id.as_str(), |i| &gate.id[..i]),
            _ => gate.id.as_str(),
        };
        for read_in in condition_exprs(expr, gate.scope.as_ref()) {
            let at = match read_in.through_with {
                true => format!(
                    "step `{by}`: `gate.approve_when` reads an input the caller's `with:` binds \
                     to `${{{{ {} }}}}`, which",
                    cel::shown(read_in.expr)
                ),
                false => format!("step `{by}`: `gate.approve_when`"),
            };
            let problems = read_problems(ir, gate, read_in, &declared, &steps);
            for p in problems {
                let d = format!("{at} {p}");
                if seen.insert(d.clone()) {
                    diagnostics.push(d);
                }
            }
        }
    }
}

/// What is wrong with the reads through `outputs` of one expression an
/// `approve_when` evaluates, each message to follow the reader's name.
fn read_problems(
    ir: &PipelineIr,
    gate: &StepSpec,
    read_in: crate::scope::ConditionExpr<'_>,
    declared: &BTreeMap<&str, Vec<String>>,
    steps: &BTreeMap<&str, &StepSpec>,
) -> Vec<String> {
    let Ok(reads) = cel::reads(read_in.expr) else {
        return vec![];
    };
    let view = read_in.scope.map(|s| &s.outputs);
    // A scope whose `inputs` are the Run's reads a name it has no view of
    // as a compiled id; a library scope reads only its view.
    let by_id = read_in.scope.is_none_or(|s| s.inputs == ScopeInputs::Run);
    let lists: BTreeSet<&str> = view
        .into_iter()
        .flatten()
        .filter(|(_, source)| matches!(source, OutputSource::Instances(_)))
        .map(|(name, _)| name.as_str())
        .collect();
    // A matrix Step read through `run.steps` is a list of its legs too, read
    // in the same forms.
    let run_lists: BTreeSet<&str> = read_in
        .scope
        .into_iter()
        .flat_map(|s| s.run_lists.keys())
        .map(String::as_str)
        .collect();
    let uses = match list_forms::list_uses(read_in.expr, &lists, &run_lists) {
        Ok(uses) => uses,
        Err(why) => return vec![why],
    };
    let mut out = Vec::new();
    for r in reads.iter().filter(|r| r.var == "outputs") {
        let read = [r.first.as_deref(), r.second.as_deref()]
            .into_iter()
            .map_while(|k| k)
            .fold("outputs".to_string(), |at, k| format!("{at}.{k}"));
        let reached: Vec<Reached> = match (&r.first, view) {
            (Some(name), Some(view)) => match view.get(name) {
                Some(OutputSource::Instances(list)) => match uses.get(name.as_str()) {
                    // A list read only for sizes, statuses and coordinates.
                    Some(results) if results.is_empty() => vec![],
                    _ => list
                        .iter()
                        .map(|i| Reached::Instance { name, id: &i.step })
                        .collect(),
                },
                Some(source) => reached_through(name, source, r.second.as_deref()),
                None if by_id => steps_named(ir, name),
                None => vec![],
            },
            (Some(name), None) => steps_named(ir, name),
            (None, Some(view)) => view
                .iter()
                .flat_map(|(name, source)| reached_through(name, source, None))
                .collect(),
            // `outputs` whole, or with a computed key, without a scope: the
            // gate's direct needs, which are all it can read. The decision
            // counts every Step upstream of the gate for such a read
            // (`unsucceeded_read`), a wider set; both refuse rather than
            // approve.
            (None, None) => gate
                .needs
                .0
                .iter()
                .map(|n| Reached::Step { name: n, id: n })
                .collect(),
        };
        let result = r.second.as_deref().unwrap_or("<name>");
        out.extend(
            reached
                .into_iter()
                .find_map(|reached| reached.problem(&read, result, declared, steps)),
        );
    }
    out
}

/// A Step an `approve_when` read reaches.
enum Reached<'a> {
    /// The Results of Step `id`, which the condition names `name`.
    Step { name: &'a str, id: &'a str },
    /// An instance `id` of the matrix Step the condition reads as the list
    /// `outputs.<name>`.
    Instance { name: &'a str, id: &'a str },
    /// Output `out` that invoke `invoke` exposes: the Result `out` of its
    /// Step `id`.
    Exposed {
        invoke: &'a str,
        out: &'a str,
        id: &'a str,
    },
}

impl Reached<'_> {
    /// Why the read `read` (of Result `result`) may not reach this Step,
    /// or `None`.
    fn problem(
        &self,
        read: &str,
        result: &str,
        declared: &BTreeMap<&str, Vec<String>>,
        steps: &BTreeMap<&str, &StepSpec>,
    ) -> Option<String> {
        let arrives = "a declared Result must arrive, so a Step that succeeds always has it";
        match *self {
            Reached::Step { id, .. } | Reached::Instance { id, .. }
                if declared.contains_key(id) =>
            {
                None
            }
            Reached::Step { name, id } | Reached::Instance { name, id }
                if steps.get(id).is_some_and(|s| s.is_gate()) =>
            {
                Some(format!(
                    "reads `{read}`, but `{name}` is a gate, which publishes no Results; read \
                     its status, `run.steps.{name}.status`"
                ))
            }
            Reached::Step { name, .. } => Some(format!(
                "reads `{read}`, but step `{name}` declares no `results:`; add `results: \
                 [{result}]` to `{name}` ({arrives}), or read only its status, \
                 `run.steps.{name}.status`"
            )),
            Reached::Instance { name, .. } => Some(format!(
                "reads the Results of `outputs.{name}`, but step `{name}` declares no \
                 `results:`; add the Results it reads to `{name}`'s `results:` ({arrives}), \
                 or read only each instance's status, \
                 `outputs.{name}.all(i, i.status == 'succeeded')`"
            )),
            Reached::Exposed { out, id, .. }
                if declared.get(id).is_some_and(|r| r.iter().any(|n| n == out)) =>
            {
                None
            }
            Reached::Exposed { invoke, out, id } if !steps.contains_key(id) => Some(format!(
                "reads `{read}`, and invoke `{invoke}` exposes `{out}` from its step `{id}`, a \
                 matrix Step, whose instances each publish their own `{out}`, so the output has \
                 no single value; expose a Step that is not a matrix"
            )),
            Reached::Exposed { invoke, out, id } => Some(format!(
                "reads `{read}`, and invoke `{invoke}` exposes `{out}` from its step `{id}`, \
                 which does not declare `{out}`; the library must list it in that step's \
                 `results:` ({arrives})"
            )),
        }
    }
}

/// The Steps a read of `outputs.<name>.<field>` reaches through `source`;
/// `field` is `None` when it is not a constant.
fn reached_through<'a>(
    name: &'a str,
    source: &'a OutputSource,
    field: Option<&str>,
) -> Vec<Reached<'a>> {
    match source {
        OutputSource::Step(id) => vec![Reached::Step { name, id }],
        OutputSource::Instances(list) => list
            .iter()
            .map(|i| Reached::Instance { name, id: &i.step })
            .collect(),
        // An output it does not expose is reported by the interface check.
        OutputSource::Invoke(exposed) => exposed
            .iter()
            .filter(|(out, _)| field.is_none_or(|f| f == out.as_str()))
            .map(|(out, id)| Reached::Exposed {
                invoke: name,
                out,
                id,
            })
            .collect(),
    }
}

/// The compiled Steps `name` names in a Pipeline-file condition: the Step
/// of that id, or each instance of the matrix Step of that id.
fn steps_named<'a>(ir: &'a PipelineIr, name: &'a str) -> Vec<Reached<'a>> {
    ir.steps
        .iter()
        .filter(|s| {
            s.id == name
                || s.id
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with('['))
        })
        .map(|s| Reached::Step { name, id: &s.id })
        .collect()
}
