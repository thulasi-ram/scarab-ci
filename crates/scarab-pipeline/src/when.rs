//! Deciding which pipelines and steps run for an event: trigger matching and
//! `when:` guards.

use crate::diagnostic::PipelineError;
use crate::ir::{upstream_follows, PipelineIr};
use crate::scope::{Scope, ScopeInputs};
use crate::step::{StepSpec, When};
use crate::{cel, event, render};
use std::collections::BTreeMap;

/// Does this pipeline fire for an event of `kind` in the given `ctx`?
///
/// The pipeline must declare the trigger kind in its `on:`; if that trigger has
/// a `when:` predicate, it must evaluate true against `ctx` (the event context,
/// e.g. `{ "event": { "branch": "main", … } }`). `kind` is the canonical trigger
/// token (`scarab_forge::TriggerKind::as_str`), passed as a string so this pure
/// crate stays independent of the forge domain (ADR-0009, 0010). A bad predicate
/// is a submit-time error (already rejected by [`validate`]).
pub fn matches_trigger(
    ir: &PipelineIr,
    kind: &str,
    ctx: &serde_json::Value,
) -> Result<bool, PipelineError> {
    let Some(filter) = ir.triggers.0.get(kind) else {
        return Ok(false);
    };
    // An upstream trigger follows one pipeline's Runs, and only the endings
    // it names.
    if kind == "upstream" {
        let Some((pipeline, statuses)) = upstream_follows(filter) else {
            return Ok(false);
        };
        let event = &ctx["event"];
        if event["pipeline"].as_str() != Some(pipeline)
            || !event["status"]
                .as_str()
                .is_some_and(|s| statuses.contains(&s))
        {
            return Ok(false);
        }
    }
    match &filter.when {
        None => Ok(true),
        Some(expr) => Ok(eval_when(expr, ctx)?.holds()),
    }
}

/// What a `when:` decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WhenOutcome {
    /// The expression decided, as written.
    Decided(bool),
    /// The expression needed `event.changed_paths` while it was unknown
    /// (absent from the context), or `event.changed_paths_known` before the
    /// forge was asked, so it counts as true (git-bug 418f55e).
    PathsUnknown,
}

impl WhenOutcome {
    fn holds(self) -> bool {
        !matches!(self, WhenOutcome::Decided(false))
    }
}

/// Whether `ctx` carries `event.changed_paths`, i.e. the list is known.
fn has_changed_paths(ctx: &serde_json::Value) -> bool {
    ctx.get("event")
        .and_then(|e| e.get(event::CHANGED_PATHS))
        .is_some()
}

/// `ctx` with each `(field, value)` set on `event`.
fn with_event_fields(
    ctx: &serde_json::Value,
    fields: &[(&str, serde_json::Value)],
) -> serde_json::Value {
    let mut out = ctx.clone();
    if let Some(ev) = out.get_mut("event").and_then(|v| v.as_object_mut()) {
        for (field, value) in fields {
            ev.insert((*field).into(), value.clone());
        }
    }
    out
}

/// Evaluate a `when:` against the trigger context `ctx` (git-bug 418f55e).
///
/// `event.changed_paths` is absent from `ctx` when the paths are unknown.
/// To the `when:` the field is always there; only its value is unknown. A
/// `when:` that reads it is evaluated with the field bound to `0`, a value
/// that is not a list: `has(event.changed_paths)` and `"changed_paths" in
/// event` are true, so neither can test for an unknown list, and every list
/// operation on it is an error. When the rest of the expression decides
/// alone (`event.branch == 'main' && …` on another branch is `false`, as
/// CEL's `&&` and `||` absorb an error on one side), that answer stands.
/// When the answer needed the list, the `when:` counts as true, so a Run is
/// never skipped for want of it. An error that no list removes (the
/// expression fails with `[]` and with `[""]` in its place) is reported as
/// before.
///
/// `event.changed_paths_known` says which case holds, so an author can
/// write `event.changed_paths_known && …` to not run on an unknown list.
/// It is `true` with a list and `false` without one. A context that has
/// neither field is one whose paths have not been asked of the forge yet
/// (ADR-0081). The answer will be one of two worlds: an unknown list with
/// the flag `false`, or a known list with the flag `true`. The `when:` is
/// evaluated in the first, and in the second with the list as `0`, `[]` and
/// `[""]`. It decides only when every one of those gives the same answer
/// (`event.branch == 'release' && …` on `main` is `false` in each); any
/// other mix counts as true, and the server asks the forge and decides
/// again. No single value for the flag would do: `==`, `!=` and `in` give
/// an answer for any value, so `event.changed_paths_known == true` would
/// decide `false` before the forge was asked. When every probe fails, the
/// error is reported as above. A context with a list but no flag (one
/// written by hand) reads the flag as `true`.
fn eval_when(expr: &str, ctx: &serde_json::Value) -> Result<WhenOutcome, PipelineError> {
    eval_when_by(event::when_reads_changed_paths(expr), ctx, |ctx| {
        cel::eval_bool(expr, ctx)
    })
}

/// [`eval_when`] for a `when:` that `eval` decides against a trigger
/// context, and that reads `event.changed_paths` when `reads_paths`: a
/// library's `when:` is read in its own scope ([`render::guard_holds`]).
fn eval_when_by(
    reads_paths: bool,
    ctx: &serde_json::Value,
    eval: impl Fn(&serde_json::Value) -> Result<bool, PipelineError>,
) -> Result<WhenOutcome, PipelineError> {
    use serde_json::json;
    if !reads_paths {
        return eval(ctx).map(WhenOutcome::Decided);
    }
    let flag_set = ctx
        .get("event")
        .and_then(|e| e.get(event::CHANGED_PATHS_KNOWN))
        .is_some();
    if has_changed_paths(ctx) {
        return if flag_set {
            eval(ctx).map(WhenOutcome::Decided)
        } else {
            let ctx = with_event_fields(ctx, &[(event::CHANGED_PATHS_KNOWN, json!(true))]);
            eval(&ctx).map(WhenOutcome::Decided)
        };
    }
    let bind = |paths: serde_json::Value, flag: Option<bool>| {
        let mut fields = vec![(event::CHANGED_PATHS, paths)];
        fields.extend(flag.map(|f| (event::CHANGED_PATHS_KNOWN, json!(f))));
        with_event_fields(ctx, &fields)
    };
    let lists = [json!([]), json!([""])];
    if flag_set {
        // Asked, and unknown (or a trigger with no list): the flag is as
        // written and only the list is bound.
        return match eval(&bind(json!(0), None)) {
            Ok(b) => Ok(WhenOutcome::Decided(b)),
            Err(e) => {
                if lists
                    .iter()
                    .any(|list| eval(&bind(list.clone(), None)).is_ok())
                {
                    Ok(WhenOutcome::PathsUnknown)
                } else {
                    Err(e)
                }
            }
        };
    }
    // Not asked yet: the forge's answer is one of two worlds. Either the list
    // is unknown and the flag `false` (W0, exactly what the pass after the
    // answer evaluates), or the list is known and the flag `true` (W1, the
    // list probed as `0`, `[]` and `[""]`). The expression decides only when
    // every probe gives the same answer; otherwise it counts as true and the
    // server asks the forge.
    let w0 = eval(&bind(json!(0), Some(false)));
    let w1: Vec<_> = std::iter::once(json!(0))
        .chain(lists.iter().cloned())
        .map(|list| eval(&bind(list, Some(true))))
        .collect();
    match w0 {
        Ok(b) if w1.iter().all(|r| matches!(r, Ok(x) if *x == b)) => Ok(WhenOutcome::Decided(b)),
        Err(e) if w1.iter().all(Result::is_err) => {
            // Every probe failed: an error that no list removes is reported,
            // as for a known flag.
            if lists
                .iter()
                .any(|list| eval(&bind(list.clone(), Some(false))).is_ok())
            {
                Ok(WhenOutcome::PathsUnknown)
            } else {
                Err(e)
            }
        }
        _ => Ok(WhenOutcome::PathsUnknown),
    }
}

/// Whether a Run of `ir` for a trigger of `kind` would read
/// `event.changed_paths`: in that trigger's `when:`, or in a `when:` that
/// decides whether a Step runs ([`step_whens`]), a library's included
/// (git-bug 418f55e). The server asks a forge for a pull request's files only
/// when this holds.
pub fn reads_changed_paths(ir: &PipelineIr, kind: &str) -> bool {
    let trigger = ir
        .triggers
        .0
        .get(kind)
        .and_then(|f| f.when.as_deref())
        .is_some_and(event::when_reads_changed_paths);
    trigger
        || ir.steps.iter().any(|step| {
            step_whens(step).is_ok_and(|whens| whens.iter().any(StepWhen::reads_changed_paths))
        })
}

/// One `when:` that decides whether a Step runs, and where it is read.
enum StepWhen<'a> {
    /// Written in the Pipeline file: read against the trigger context.
    Run(&'a str),
    /// Written in a library: read in its scope ([`render::guard_holds`]),
    /// with the trigger's `event`.
    Library { expr: &'a str, scope: &'a Scope },
}

impl StepWhen<'_> {
    /// Only the `when:` itself can read `event.changed_paths`: the compiler
    /// refuses a caller's template that reads it.
    fn reads_changed_paths(&self) -> bool {
        match self {
            StepWhen::Run(expr) | StepWhen::Library { expr, .. } => {
                event::when_reads_changed_paths(expr)
            }
        }
    }

    /// What the `when:` decides for Step `step` under `ctx`, with the Run's
    /// launch parameters `params`. A library's `when:` gets the same
    /// handling of unknown `event.changed_paths` as one in the Pipeline file
    /// ([`eval_when`]).
    fn eval(
        &self,
        step: &str,
        ctx: &serde_json::Value,
        params: &BTreeMap<String, serde_json::Value>,
    ) -> Result<WhenOutcome, PipelineError> {
        match self {
            StepWhen::Run(expr) => eval_when(expr, ctx),
            StepWhen::Library { expr, scope } => {
                eval_when_by(self.reads_changed_paths(), ctx, |ctx| {
                    let empty = serde_json::Map::new();
                    let event = ctx
                        .get("event")
                        .and_then(serde_json::Value::as_object)
                        .unwrap_or(&empty);
                    render::guard_holds(expr, scope, params, event)
                        .map_err(|e| PipelineError::Cel(format!("step `{step}`: {e}")))
                })
            }
        }
    }
}

/// The `when:`s that decide whether `step` runs, outermost first: its own
/// `when:` for a Step written in the Pipeline file; for a Step or gate
/// inlined from a library, its [`guards`](StepSpec::guards), each in the
/// scope it was written in (ADR-0076).
fn step_whens(step: &StepSpec) -> Result<Vec<StepWhen<'_>>, PipelineError> {
    if step.origin.is_empty() {
        return Ok(step
            .when
            .as_ref()
            .map(|When(e)| StepWhen::Run(e.as_str()))
            .into_iter()
            .collect());
    }
    step.guards
        .iter()
        .rev()
        .map(|g| {
            let scope = step
                .scope
                .as_ref()
                .and_then(|s| s.at(g.caller_hops))
                .ok_or_else(|| {
                    PipelineError::Cel(format!(
                        "step `{}`: a `when:` has no scope to be read in",
                        step.id
                    ))
                })?;
            Ok(match scope.inputs {
                ScopeInputs::Run => StepWhen::Run(g.when.as_str()),
                ScopeInputs::Bound(_) => StepWhen::Library {
                    expr: g.when.as_str(),
                    scope,
                },
            })
        })
        .collect()
}

/// What the `when:`s of `step` decide, outermost first: `false` at the
/// first that does not hold (an inner one is not evaluated), else
/// `PathsUnknown` if one counted as true for unknown paths.
fn step_outcome(
    step: &StepSpec,
    ctx: &serde_json::Value,
    params: &BTreeMap<String, serde_json::Value>,
) -> Result<WhenOutcome, PipelineError> {
    let mut outcome = WhenOutcome::Decided(true);
    for when in step_whens(step)? {
        match when.eval(&step.id, ctx, params)? {
            WhenOutcome::Decided(false) => return Ok(WhenOutcome::Decided(false)),
            WhenOutcome::PathsUnknown => outcome = WhenOutcome::PathsUnknown,
            WhenOutcome::Decided(true) => {}
        }
    }
    Ok(outcome)
}

/// Where a Run of `ir` for a trigger of `kind` counted a `when:` as true
/// because it needed `event.changed_paths` while they were unknown: `on.<kind>`
/// for the trigger, ``step `<id>` `` for a Step (git-bug 418f55e). Empty when
/// the paths are known or no `when:` needed them. The server writes these
/// into the Run's event log. [`changed_paths_unapplied_with_params`] with no
/// launch parameters (a webhook Run).
pub fn changed_paths_unapplied(
    ir: &PipelineIr,
    kind: &str,
    ctx: &serde_json::Value,
) -> Result<Vec<String>, PipelineError> {
    changed_paths_unapplied_with_params(ir, kind, ctx, &BTreeMap::new())
}

/// [`changed_paths_unapplied`] for a Run created with launch parameters
/// `params`, which a library's `when:` may read through its inputs.
pub fn changed_paths_unapplied_with_params(
    ir: &PipelineIr,
    kind: &str,
    ctx: &serde_json::Value,
    params: &BTreeMap<String, serde_json::Value>,
) -> Result<Vec<String>, PipelineError> {
    let mut out = Vec::new();
    if has_changed_paths(ctx) || !reads_changed_paths(ir, kind) {
        return Ok(out);
    }
    if let Some(expr) = ir.triggers.0.get(kind).and_then(|f| f.when.as_deref()) {
        if eval_when(expr, ctx)? == WhenOutcome::PathsUnknown {
            out.push(format!("on.{kind}"));
        }
    }
    for step in &ir.steps {
        if step_outcome(step, ctx, params)? == WhenOutcome::PathsUnknown {
            out.push(format!("step `{}`", step.id));
        }
    }
    Ok(out)
}

/// Return the ids of steps whose `when:` guard is **false** under `ctx` — the
/// steps to prune (ADR-0009, 0033). A step with no `when:` is always included.
/// [`excluded_steps_with_params`] with no launch parameters (a webhook Run).
///
/// The run keeps the *full* DAG (edges intact) and marks these steps `Skipped`,
/// so the engine's dep cascade transitively skips their descendants (ADR-0033) —
/// pruning here does not drop edges, which is what makes transitive skip work.
pub fn excluded_steps(
    ir: &PipelineIr,
    ctx: &serde_json::Value,
) -> Result<Vec<String>, PipelineError> {
    excluded_steps_with_params(ir, ctx, &BTreeMap::new())
}

/// [`excluded_steps`] for a Run created with launch parameters `params`.
///
/// A Step written in the Pipeline file is decided by its `when:` against
/// `ctx` (the trigger event), as it always was. A Step or gate inlined from a
/// library is decided by its [`guards`](StepSpec::guards), outermost first,
/// each in the scope it was written in (ADR-0076): an invoke Step's `when` in
/// the Pipeline file against `ctx`, any other in its library scope, where a
/// caller's `with:` template renders with `params` and `event` is `ctx`'s.
pub fn excluded_steps_with_params(
    ir: &PipelineIr,
    ctx: &serde_json::Value,
    params: &BTreeMap<String, serde_json::Value>,
) -> Result<Vec<String>, PipelineError> {
    let mut excluded = Vec::new();
    for step in &ir.steps {
        if !step_outcome(step, ctx, params)?.holds() {
            excluded.push(step.id.clone());
        }
    }
    Ok(excluded)
}
