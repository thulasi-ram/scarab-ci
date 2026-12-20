//! Conditions decided once, when their Step is reached: a gate's
//! `approve_when` (ADR-0091 §2, ADR-0095 §3) and a Step's `skip_when`
//! (ADR-0094). Each reads the Results and statuses upstream of its Step,
//! bound by the renderer a launch uses ([`condition_context`]), and records
//! the values it read.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::{condition_context, Results, StepStatuses};
use crate::cel;
use crate::scope::{condition_exprs, Scope};
use crate::validate::list_forms;

/// What a gate's `approve_when` decided when the gate was reached (ADR-0091
/// §2): [`decide_condition`].
#[derive(Debug, Clone, PartialEq)]
pub struct ConditionDecision {
    /// Only a value that is exactly `true` approves.
    pub approved: bool,
    /// The values the condition read, by the path it read them at
    /// (`outputs.coverage.percent`). A read with no value is absent.
    pub values: BTreeMap<String, Value>,
    /// Why it did not approve, when that is not a plain `false`: a read with
    /// no value (a Result the Step did not publish), a value of the wrong
    /// type, an error.
    pub reason: Option<String>,
}

/// Decide gate condition `expr` once, when its gate is reached, by the
/// binder a launch and a plugin gate's `with:` use: `outputs` the `results`
/// of the gate's `needs`, `run` the `statuses` of the Steps upstream of it,
/// `inputs`, `matrix` and `event` as a template on the gate reads them, in
/// its `scope`. Never fails: anything but `true` leaves the gate waiting
/// for a person.
///
/// It approves only when every Step whose `outputs` it reads succeeded
/// (ADR-0095 §3): each instance of a matrix need it reads as a list, the
/// instance it reads by id, each plain need. A Result nobody published reads
/// as `{}`, as in `skip_when`, so `!has(...)` of an allowed failure is true;
/// this rule, not the reading, keeps it from approving, whatever form the
/// condition is written in. A read of `run.steps.<id>.status` is not a read
/// of Results and is not covered.
///
/// `ir_version` is the stored Run's. The `{}` reading is safe only with the
/// compile check that came with it ([`crate::IR_VERSION_APPROVE_WHEN_OUTPUTS`]):
/// a Step read through `outputs` declares the Results the condition reads,
/// and a declared Result must arrive. A Run compiled before it may read a
/// Step that declares none and published nothing, so there a read through
/// `outputs` with no value leaves the condition with no value, as before.
#[allow(clippy::too_many_arguments)]
pub fn decide_condition(
    expr: &str,
    scope: Option<&Scope>,
    matrix_values: &BTreeMap<String, String>,
    params: &BTreeMap<String, Value>,
    results: &Results,
    statuses: &StepStatuses,
    event: &Map<String, Value>,
    ir_version: u32,
) -> ConditionDecision {
    let unpublished = match ir_version >= crate::IR_VERSION_APPROVE_WHEN_OUTPUTS {
        true => Unpublished::Empty,
        false => Unpublished::NoValue,
    };
    let (value, values) = evaluate_condition(
        expr,
        scope,
        matrix_values,
        params,
        results,
        statuses,
        event,
        unpublished,
    );
    if let Some(reason) = unsucceeded_read(expr, scope, statuses) {
        return ConditionDecision {
            approved: false,
            values,
            reason: Some(reason),
        };
    }
    match value {
        Ok(approved) => ConditionDecision {
            approved,
            values,
            reason: None,
        },
        Err(Undecided::NotMet(reason) | Undecided::NoValue(reason)) => ConditionDecision {
            approved: false,
            values,
            reason: Some(reason),
        },
    }
}

/// What a Step's `skip_when` decided when the Step was reached (ADR-0094):
/// [`decide_skip_when`]. Each carries the values the condition read, by the
/// path it read them at (`outputs.plan.changes`); a read with no value is
/// absent.
#[derive(Debug, Clone, PartialEq)]
pub enum SkipDecision {
    /// The condition is `true`: the Step is **Skipped by condition**.
    Skip { values: BTreeMap<String, Value> },
    /// The condition is `false`, or it reads a list of matrix legs that is
    /// empty or a `filter` of one that keeps no leg, and so says nothing of
    /// any leg: a container Step runs, and a gate is decided as it would be
    /// without the key. `reason` says which, for the gate to show.
    NoSkip {
        values: BTreeMap<String, Value>,
        reason: String,
    },
    /// The condition has no value: a read with no value (a Result the Step
    /// did not publish), a value that is not `true` or `false`, or an error.
    /// A container Step fails with failure class `config`, not retried; a
    /// gate is decided as without the key. `reason` says what has no value
    /// or what went wrong, without the expression.
    Error {
        values: BTreeMap<String, Value>,
        reason: String,
    },
}

impl SkipDecision {
    /// Whether the Step is skipped.
    pub fn skips(&self) -> bool {
        matches!(self, SkipDecision::Skip { .. })
    }

    /// The values the condition read.
    pub fn values(&self) -> &BTreeMap<String, Value> {
        match self {
            SkipDecision::Skip { values }
            | SkipDecision::NoSkip { values, .. }
            | SkipDecision::Error { values, .. } => values,
        }
    }
}

/// The scope a Step's `skip_when` reads, given its `skip_scope`, its own
/// `scope` and whether it is a plugin gate (its `plugin_gate` is set): the
/// `skip_scope` a Run stored before
/// [`IR_VERSION_MATRIX_LISTS`](crate::IR_VERSION_MATRIX_LISTS) holds for
/// the condition alone, when there is one, so that Run keeps the reading it
/// was compiled with; else, for a plugin gate, whose condition was written
/// on the `invoke:` Step, that Step's scope, the gate's caller; else its
/// own, where a matrix need is a list since that version. Pass the result
/// to [`decide_skip_when`].
pub fn skip_when_scope<'a>(
    skip_scope: Option<&'a Scope>,
    scope: Option<&'a Scope>,
    plugin_gate: bool,
) -> Option<&'a Scope> {
    skip_scope.or(match plugin_gate {
        true => scope.and_then(|s| s.caller.as_deref()),
        false => scope,
    })
}

/// Decide Step condition `skip_when` `expr` once, when its Step is reached
/// (ADR-0094 §1), by the binder [`decide_condition`] uses, in `scope` (from
/// [`skip_when_scope`]): `outputs` the `results` of the Step's `needs`
/// (a matrix need as the list of its instances), `run` the `statuses` of
/// the Steps upstream of it, `inputs`, `matrix` and `event`. Only a value
/// that is exactly `true` skips; `false` is told apart from a condition
/// with no value, which a container Step fails on.
pub fn decide_skip_when(
    expr: &str,
    scope: Option<&Scope>,
    matrix_values: &BTreeMap<String, String>,
    params: &BTreeMap<String, Value>,
    results: &Results,
    statuses: &StepStatuses,
    event: &Map<String, Value>,
) -> SkipDecision {
    let (value, values) = evaluate_condition(
        expr,
        scope,
        matrix_values,
        params,
        results,
        statuses,
        event,
        Unpublished::Empty,
    );
    match value {
        Ok(true) => SkipDecision::Skip { values },
        Ok(false) => SkipDecision::NoSkip {
            values,
            reason: "`skip_when` is false".to_string(),
        },
        Err(Undecided::NotMet(reason)) => SkipDecision::NoSkip { values, reason },
        Err(Undecided::NoValue(reason)) => SkipDecision::Error { values, reason },
    }
}

/// Why an `approve_when` that reads `expr` is not decided (ADR-0095 §3):
/// the first Step whose `outputs` it reads, in `scope`, that did not
/// succeed by `statuses`. An allowed failure publishes no Results, and a
/// condition over what it did not publish must not release the gate. A read
/// of an input that a caller's `with:` binds to a template over `outputs`
/// is a read of those `outputs`, in the caller's scope
/// ([`condition_exprs`]).
///
/// A read that names no Step as a constant (`outputs` whole, `outputs[k]`)
/// counts every Step it could be: each one the scope can read, or without a
/// scope each Step upstream of the gate. That is wider than the compile
/// check, which counts the gate's direct `needs` for such a read
/// (`validate_declared_reads`); both refuse rather than approve. A name with
/// no status names no Step upstream of the gate (a matrix Step's own id,
/// whose instances have the statuses), and reads as `{}` too, so it does
/// not approve either. `None` when each succeeded.
fn unsucceeded_read(expr: &str, scope: Option<&Scope>, statuses: &StepStatuses) -> Option<String> {
    steps_read(expr, scope, statuses)
        .into_iter()
        .find_map(|id| match statuses.get(&id).map(String::as_str) {
            Some("succeeded") => None,
            Some("failed") => Some(format!("`{id}` was an allowed failure")),
            Some(status) => Some(format!("`{id}` is {status}, not succeeded")),
            None => Some(format!("no Step `{id}` succeeded upstream of the gate")),
        })
}

/// The compiled ids of the Steps a condition `expr` reads through
/// `outputs`, in `scope`, itself and through each input a caller's `with:`
/// binds to a template ([`condition_exprs`]). A read that names no Step as
/// a constant (`outputs` whole, `outputs[k]`, in a macro or a list) counts
/// every Step it could be: each one the scope can read, or without a scope
/// each Step upstream of the gate, by `statuses`.
fn steps_read(expr: &str, scope: Option<&Scope>, statuses: &StepStatuses) -> Vec<String> {
    let mut steps: Vec<String> = Vec::new();
    for read_in in condition_exprs(expr, scope) {
        let Ok(reads) = cel::reads(read_in.expr) else {
            continue;
        };
        for r in reads.iter().filter(|r| r.var == "outputs") {
            let (name, field) = (r.first.as_deref(), r.second.as_deref());
            match (read_in.scope, name) {
                (Some(scope), _) => steps.extend(
                    scope
                        .output_steps(name, field)
                        .into_iter()
                        .map(String::from),
                ),
                (None, Some(name)) => steps.push(name.to_string()),
                (None, None) => steps.extend(statuses.keys().cloned()),
            }
        }
    }
    steps
}

/// How a condition reads `outputs.<id>` of a need that published no Result.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unpublished {
    /// It reads as `{}`, so `has(outputs.<id>.<name>)` is false instead of
    /// an error (ADR-0094 §3). `skip_when` reads it so, and `approve_when`
    /// of a Run compiled with the check that every Result it reads is
    /// declared (ADR-0095 §3).
    Empty,
    /// A read through `outputs` with no value, or that reaches a Step which
    /// published nothing (the whole of `outputs`, an instance of a list, an
    /// invoke's output), leaves the condition with no value, whatever form
    /// it is in: `approve_when` of a Run compiled
    /// before that check, where `!has(...)` of a need that published
    /// nothing must not release the gate (ADR-0091 §2).
    NoValue,
}

/// Why a condition decided when its Step is reached has no `true` or
/// `false`.
enum Undecided {
    /// It reads a list of matrix legs that is empty, or a `filter` of one
    /// that keeps no leg (ADR-0095 §2): `[].all(...)` is true whatever the
    /// legs did, so the condition is not met. An `approve_when` does not
    /// approve, a `skip_when` does not skip: the Step runs.
    NotMet(String),
    /// A read with no value, a value that is not `true` or `false`, or an
    /// error.
    NoValue(String),
}

/// Evaluate a condition decided when its Step is reached (`approve_when`,
/// `skip_when`): its value, or why it has none ([`Undecided`]), and the
/// values it read.
#[allow(clippy::too_many_arguments)]
fn evaluate_condition(
    expr: &str,
    scope: Option<&Scope>,
    matrix_values: &BTreeMap<String, String>,
    params: &BTreeMap<String, Value>,
    results: &Results,
    statuses: &StepStatuses,
    event: &Map<String, Value>,
    unpublished: Unpublished,
) -> (Result<bool, Undecided>, BTreeMap<String, Value>) {
    let mut ctx =
        match condition_context(expr, scope, matrix_values, params, results, statuses, event) {
            Ok(ctx) => ctx,
            Err(e) => return (Err(Undecided::NoValue(e)), BTreeMap::new()),
        };
    let reads = cel::reads(expr).unwrap_or_default();
    // A need that published no Result reads as `{}` ([`Unpublished`]). The
    // compiler allows an `outputs.<id>` read only of a Step the condition
    // may read.
    if let (Unpublished::Empty, Some(Value::Object(outputs))) =
        (unpublished, ctx.get_mut("outputs"))
    {
        for name in reads
            .iter()
            .filter(|r| r.var == "outputs")
            .filter_map(|r| r.first.clone())
        {
            outputs
                .entry(name)
                .or_insert_with(|| Value::Object(Map::new()));
        }
    }
    let ctx = Value::Object(ctx);
    let (values, missing) = condition_reads(expr, &ctx);
    // A matrix need whose `exclude` removed every combination lists nothing,
    // and `[].all(...)` is true: the compiler refuses such a need, and a Run
    // compiled before it did is not met (ADR-0095 §2).
    if let Some(path) = empty_list_read(&reads, &ctx) {
        return (
            Err(Undecided::NotMet(format!(
                "`{path}` lists no legs: its matrix keeps no combination"
            ))),
            values,
        );
    }
    // A `filter` whose test on coordinates keeps no leg returns `[]` too.
    // The compiler refuses one it can decide; one that compares a
    // coordinate with `inputs`, `event` or `matrix` is decided here. One
    // that keeps no leg because of the legs' Results or statuses is not.
    if let Some(path) = list_forms::empty_filter_at_run(expr, &ctx) {
        return (
            Err(Undecided::NotMet(format!(
                "a `filter` over `{path}` keeps no leg, so the condition is not met"
            ))),
            values,
        );
    }
    if unpublished == Unpublished::NoValue {
        if let Some(path) = unread_output(&reads, &ctx) {
            return (
                Err(Undecided::NoValue(format!("`{path}` has no value"))),
                values,
            );
        }
        // Any other read that reaches a Step which published nothing: the
        // whole of `outputs` (`size(outputs) == 0`), a computed name, a list
        // whose instance reads `results: {}`, an invoke's output, here or
        // through a caller's `with:`. Counted wide, so it waits rather than
        // approves.
        if let Some(id) = steps_read(expr, scope, statuses)
            .into_iter()
            .find(|id| !results.contains_key(id))
        {
            return (
                Err(Undecided::NoValue(format!("`{id}` published no Result"))),
                values,
            );
        }
    }
    let value = match cel::eval(expr, &ctx) {
        Ok(Value::Bool(b)) => Ok(b),
        Ok(other) => Err(Undecided::NoValue(format!(
            "the condition is `{other}`, not `true` or `false`"
        ))),
        Err(e) => Err(Undecided::NoValue(match missing {
            Some(path) => format!("`{path}` has no value"),
            None => e.to_string(),
        })),
    };
    (value, values)
}

/// The path of the first read among `reads` through `outputs` that has no
/// value in `ctx`: a need that published nothing, a Result it did not
/// publish, an invoke's exposed output its Step did not publish.
fn unread_output(reads: &[cel::Read], ctx: &Value) -> Option<String> {
    reads.iter().filter(|r| r.var == "outputs").find_map(|r| {
        let keys: Vec<&str> = [&r.first, &r.second, &r.third]
            .into_iter()
            .map_while(|k| k.as_deref())
            .collect();
        let mut value = ctx.get("outputs");
        for k in &keys {
            value = value.and_then(|v| v.get(*k));
        }
        value.is_none().then(|| {
            std::iter::once("outputs")
                .chain(keys)
                .collect::<Vec<_>>()
                .join(".")
        })
    })
}

/// The path of the first list among `reads` that is empty in `ctx`:
/// `outputs.<name>`, or `run.steps.<name>` (ADR-0095 §1), which every
/// upstream matrix Step reaches as some Step's need, so it cannot be empty
/// today; checked too. A read of `outputs` or `run.steps` whole, or with a
/// computed key, may reach any of them.
fn empty_list_read(reads: &[cel::Read], ctx: &Value) -> Option<String> {
    let empty = |v: &Value| v.as_array().is_some_and(Vec::is_empty);
    let first_empty = |map: Option<&Map<String, Value>>, name: Option<&String>| {
        let map = map?;
        match name {
            Some(name) => map.get(name).filter(|v| empty(v)).map(|_| name.clone()),
            None => map.iter().find(|(_, v)| empty(v)).map(|(n, _)| n.clone()),
        }
    };
    let outputs = ctx.get("outputs").and_then(Value::as_object);
    let steps = ctx
        .get("run")
        .and_then(|run| run.get("steps"))
        .and_then(Value::as_object);
    reads
        .iter()
        .find_map(|r| match (r.var.as_str(), r.first.as_deref()) {
            ("outputs", _) => {
                first_empty(outputs, r.first.as_ref()).map(|name| format!("outputs.{name}"))
            }
            ("run", Some("steps") | None) => {
                first_empty(steps, r.second.as_ref()).map(|name| format!("run.steps.{name}"))
            }
            _ => None,
        })
}

/// The values `expr` reads from `ctx`, by path, and the first read with a
/// member that has no value. A read of a whole variable is not listed.
fn condition_reads(expr: &str, ctx: &Value) -> (BTreeMap<String, Value>, Option<String>) {
    let mut values = BTreeMap::new();
    let mut missing = None;
    for r in cel::reads(expr).unwrap_or_default() {
        let keys: Vec<&str> = [&r.first, &r.second, &r.third]
            .into_iter()
            .map_while(|k| k.as_deref())
            .collect();
        if keys.is_empty() {
            continue;
        }
        let path = std::iter::once(r.var.as_str())
            .chain(keys.iter().copied())
            .collect::<Vec<_>>()
            .join(".");
        let mut value = ctx.get(&r.var);
        for k in &keys {
            value = value.and_then(|v| v.get(*k));
        }
        match value {
            Some(v) => {
                values.insert(path, v.clone());
            }
            None if missing.is_none() => missing = Some(path),
            None => {}
        }
    }
    (values, missing)
}
