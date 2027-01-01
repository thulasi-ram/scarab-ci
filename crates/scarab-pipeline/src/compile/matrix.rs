//! Static matrix expansion (ADR-0023): matrix inputs and the concrete steps a
//! matrixed step becomes.

use crate::cel;
use crate::compile::level::Level;
use crate::compile::limits::{
    ir_too_large, json_len, too_many_steps, MAX_COMPILED_IR_BYTES, MAX_COMPILED_STEPS,
    MAX_MATRIX_COMBINATIONS, MAX_MATRIX_COMBINATIONS_PER_COMPILE, MAX_MATRIX_EXCLUDES,
    MAX_MATRIX_EXCLUDE_CHECKS,
};
use crate::ir::SIDECAR_LOG_SEPARATOR;
use crate::scope::{BoundValue, ScopeInputs};
use crate::step::{
    exact_input_name, exact_matrix_dimension, is_cloud_identity_target_name, AllowFailure,
    CoordinatePlacement, Matrix, MatrixDimension, PlacementProfiles, StepSpec,
    MAX_CLOUD_IDENTITY_NAME_CHARS,
};
use crate::validate::interface::MATRIX_INPUT_VALUE_FORBIDDEN;
use std::collections::{BTreeMap, BTreeSet};

/// The matrix work one compile has done, against
/// [`MAX_MATRIX_COMBINATIONS_PER_COMPILE`] and
/// [`MAX_MATRIX_EXCLUDE_CHECKS`].
#[derive(Default)]
pub(crate) struct MatrixWork {
    combinations: usize,
    checks: usize,
}

/// Resolve each dimension of a library Step's `matrix` written as
/// `${{ inputs.<name> }}` from the invocation's bindings at `level`: the
/// caller's literal `with:` value or the input's default, a string split on
/// commas and whitespace into the dimension's values. `Ok(None)` when no
/// dimension is written that way; `Err` after pushing why it cannot be
/// resolved. A caller's template is refused: it has a value only when a
/// Step launches, and a matrix expands when the Pipeline compiles.
pub(crate) fn resolve_matrix_inputs(
    step: &StepSpec,
    matrix: &Matrix,
    level: &Level<'_>,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Result<Option<Matrix>, ()> {
    if !matrix
        .dimensions
        .values()
        .any(|d| matches!(d, MatrixDimension::Input(_)))
    {
        return Ok(None);
    }
    let at = format!("library `{label}`, step `{}`", step.id);
    let declared = level.library.map_or(&[][..], |(_, d)| d);
    let bindings = match &level.scope.inputs {
        ScopeInputs::Bound(b) => Some(b),
        ScopeInputs::Run => None,
    };
    let before = diagnostics.len();
    let mut out = matrix.clone();
    for (dim, values) in &mut out.dimensions {
        let MatrixDimension::Input(text) = values else {
            continue;
        };
        let Some(name) = exact_input_name(text) else {
            diagnostics.push(format!(
                "{at}: matrix dimension `{dim}` is `{}`; a dimension is a list of values, or \
                 exactly `${{{{ inputs.<name> }}}}` to take its values from an input",
                cel::shown(text)
            ));
            continue;
        };
        let reads = format!("{at}: matrix dimension `{dim}` reads `inputs.{name}`");
        let Some(param) = declared.iter().find(|p| p.name == name) else {
            diagnostics.push(format!(
                "{reads}, which library `{label}` does not declare in `interface.inputs`"
            ));
            continue;
        };
        // An installed library is checked with its defaults: without one,
        // the matrix has no values to check.
        if param.default.is_none() {
            diagnostics.push(format!(
                "{reads}, which has no default; an input that a matrix reads needs a default, so \
                 the library is checked with real values when it is installed"
            ));
            continue;
        }
        let value = match bindings.and_then(|b| b.get(&name)).map(|b| &b.value) {
            Some(BoundValue::Literal(v)) => v,
            // A file or a secret input has no default, refused above.
            Some(BoundValue::File(_) | BoundValue::Secret(_)) => continue,
            Some(BoundValue::Template(t)) => {
                diagnostics.push(format!(
                    "{reads}, which the caller's `with:` binds to the template `{}`; a matrix \
                     expands when the Pipeline compiles and a template has a value only when a \
                     Step launches, so write the values in `with.{name}` as text",
                    cel::shown(t)
                ));
                continue;
            }
            // Not set and no default, or a value that does not convert
            // (also reported with the caller's `with:`).
            None => {
                diagnostics.push(format!(
                    "{reads}, which has no value: the caller's `with:` does not set it (or sets \
                     a value that does not convert) and it has no default"
                ));
                continue;
            }
        };
        let serde_json::Value::String(list) = value else {
            diagnostics.push(format!(
                "{reads}, which is `{value}`, not text; declare it as a `string` and list the \
                 values separated by commas or spaces"
            ));
            continue;
        };
        // The first problem only: the text may be long. The number of
        // values is bounded when the matrix expands.
        if list.contains("${{") {
            diagnostics.push(format!(
                "{reads}, whose value holds `${{{{`; a matrix expands when the Pipeline compiles, \
                 so write the values as text"
            ));
            continue;
        }
        let dim_before = diagnostics.len();
        let mut resolved: Vec<String> = Vec::new();
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for v in list
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|v| !v.is_empty())
        {
            if let Some(c) = v
                .chars()
                .find(|c| MATRIX_INPUT_VALUE_FORBIDDEN.contains(c) || c.is_control())
            {
                diagnostics.push(format!(
                    "{reads}, whose value `{}` holds `{}`; a value from an input may not hold \
                     `[`, `]`, `,`, `=`, `{SIDECAR_LOG_SEPARATOR}` or a control character, which \
                     would break the Step's id or a `placement_profiles` key",
                    cel::shown(&v.escape_debug().to_string()),
                    c.escape_debug()
                ));
                break;
            }
            if v.contains(SIDECAR_LOG_SEPARATOR) {
                diagnostics.push(format!(
                    "{reads}, whose value `{}` holds `{SIDECAR_LOG_SEPARATOR}`, which Scarab \
                     uses to name a Step's sidecar logs; a Step id may not contain it",
                    cel::shown(v)
                ));
                break;
            }
            if !seen.insert(v) {
                diagnostics.push(format!("{reads}, which names `{}` twice", cel::shown(v)));
                break;
            }
            resolved.push(v.to_string());
        }
        if resolved.is_empty() && diagnostics.len() == dim_before {
            diagnostics.push(format!(
                "{reads}, which names no value; list at least one, separated by commas or spaces"
            ));
        }
        *values = MatrixDimension::Values(resolved);
    }
    if diagnostics.len() > before {
        Err(())
    } else {
        Ok(Some(out))
    }
}

/// Expand one authored step into its concrete instances.
///
/// A step without a matrix yields itself (with an explicitly cleared `matrix`).
/// A step with a matrix yields the cartesian product of its dimensions; each
/// instance gets a deterministic id `id[k1=v1,k2=v2]` (keys sorted) and its
/// coordinate recorded in [`StepSpec::matrix_values`].
pub(crate) fn expand_step(step: &StepSpec, work: &mut MatrixWork) -> Result<Vec<StepSpec>, String> {
    let Some(matrix) = &step.matrix else {
        let mut base = step.clone();
        base.matrix = None;
        resolve_targets(&mut base, &BTreeMap::new())?;
        return Ok(vec![base]);
    };

    if matrix.dimensions.is_empty() {
        return Err(format!("step `{}`: matrix has no dimensions", step.id));
    }
    // A dimension written as text was resolved when its library was
    // inlined; one left here is not in a library.
    let mut dimensions: BTreeMap<&String, &Vec<String>> = BTreeMap::new();
    for (dim, values) in &matrix.dimensions {
        let values = match values {
            MatrixDimension::Values(v) => v,
            MatrixDimension::Input(text) => {
                return Err(match exact_input_name(text) {
                    Some(_) => format!(
                        "step `{}`: matrix dimension `{dim}` is `{}`; only a library \
                         Step's matrix may take its values from an input (the invoke's \
                         `with:` value or the input's default), so list the values here",
                        step.id,
                        cel::shown(text)
                    ),
                    None => format!(
                        "step `{}`: matrix dimension `{dim}` is `{}`; a dimension is a list \
                         of values",
                        step.id,
                        cel::shown(text)
                    ),
                });
            }
        };
        if values.is_empty() {
            return Err(format!(
                "step `{}`: matrix dimension `{dim}` has no values",
                step.id
            ));
        }
        dimensions.insert(dim, values);
    }
    // Refuse a product over the bound before building it. The cap on Steps
    // applies to the combinations `exclude` keeps, below.
    let combinations = dimensions
        .values()
        .try_fold(1usize, |n, v| n.checked_mul(v.len()));
    if combinations.is_none_or(|n| n > MAX_MATRIX_COMBINATIONS) {
        return Err(format!(
            "step `{}`: the matrix has more than {MAX_MATRIX_COMBINATIONS} combinations before \
             `exclude`; the limit is {MAX_MATRIX_COMBINATIONS}",
            step.id
        ));
    }

    let n = combinations.unwrap_or(0);
    // Every matrix of the compile (a library's, each time it is inlined)
    // counts against one bound.
    work.combinations = work.combinations.saturating_add(n);
    if work.combinations > MAX_MATRIX_COMBINATIONS_PER_COMPILE {
        return Err(format!(
            "step `{}`: the pipeline's matrices have more than \
             {MAX_MATRIX_COMBINATIONS_PER_COMPILE} combinations in all before `exclude`, \
             counting a library's each time it is inlined; the limit is \
             {MAX_MATRIX_COMBINATIONS_PER_COMPILE}",
            step.id
        ));
    }
    // `allow_failure.when` is one more predicate over the same combinations.
    let allow_when = step.allow_failure.as_ref().and_then(|a| a.when.as_deref());
    if matrix.exclude.len() > MAX_MATRIX_EXCLUDES {
        return Err(format!(
            "step `{}`: the matrix has {} `exclude` predicates; the limit is \
             {MAX_MATRIX_EXCLUDES}",
            step.id,
            matrix.exclude.len()
        ));
    }
    work.checks = work
        .checks
        .saturating_add(n.saturating_mul(matrix.exclude.len() + usize::from(allow_when.is_some())));
    if work.checks > MAX_MATRIX_EXCLUDE_CHECKS {
        return Err(format!(
            "step `{}`: the pipeline's matrices need more than {MAX_MATRIX_EXCLUDE_CHECKS} \
             `exclude` and `allow_failure.when` checks in all (each matrix's combinations times \
             its predicates, counting a library's each time it is inlined); the limit is \
             {MAX_MATRIX_EXCLUDE_CHECKS}",
            step.id
        ));
    }

    // A combination is a number: each dimension's value index, in the
    // (sorted) dimension order, the last changing fastest. Nothing is copied
    // per combination until the kept ones are known to fit.
    let dims: Vec<(&String, &Vec<String>)> = dimensions.into_iter().collect();
    let mut stride = vec![1usize; dims.len()];
    for k in (0..dims.len().saturating_sub(1)).rev() {
        stride[k] = stride[k + 1] * dims[k + 1].1.len();
    }
    let index = |c: usize, k: usize| (c / stride[k]) % dims[k].1.len();
    let values: Vec<Vec<std::sync::Arc<String>>> = dims
        .iter()
        .map(|(_, v)| v.iter().map(|s| std::sync::Arc::new(s.clone())).collect())
        .collect();

    let space = Space {
        dims: &dims,
        values: &values,
        stride: &stride,
        n,
    };
    // Drop combinations excluded by a CEL predicate (evaluated against the
    // combination's own coordinate, each dimension bound as a variable).
    let mut keep = vec![true; n];
    for pred in &matrix.exclude {
        let excluded = space
            .holds(pred, &keep)
            .map_err(|e| format!("step `{}`: {e}", step.id))?;
        for (k, out) in keep.iter_mut().zip(excluded) {
            if out {
                *k = false;
            }
        }
    }
    // Which kept combinations keep `allow_failure`: those where
    // its `when` holds, decided here as `exclude` is.
    let allowed = match allow_when {
        Some(pred) => Some(
            space
                .holds(pred, &keep)
                .map_err(|e| format!("step `{}`: `allow_failure.when`: {e}", step.id))?,
        ),
        None => None,
    };
    let kept: Vec<usize> = (0..n).filter(|&c| keep[c]).collect();
    if kept.len() > MAX_COMPILED_STEPS {
        return Err(too_many_steps(&format!("step `{}`", step.id)));
    }
    // Each kept combination is a copy of the Step plus its coordinate,
    // written three times (id, `matrix_values`, the scope's `matrix`):
    // refuse before copying.
    let each = json_len(step, MAX_COMPILED_IR_BYTES).unwrap_or(usize::MAX);
    let coordinate_len = |c: usize| -> usize {
        (0..dims.len())
            .map(|k| dims[k].0.len() + dims[k].1[index(c, k)].len() + 8)
            .sum()
    };
    let total = kept.iter().try_fold(0usize, |t, &c| {
        let next = t
            .saturating_add(each)
            .saturating_add(coordinate_len(c).saturating_mul(3));
        (next <= MAX_COMPILED_IR_BYTES).then_some(next)
    });
    if total.is_none() {
        return Err(ir_too_large(&format!("step `{}`", step.id)));
    }
    let coordinates: Vec<(BTreeMap<String, String>, bool)> = kept
        .iter()
        .map(|&c| {
            let coord = (0..dims.len())
                .map(|k| (dims[k].0.clone(), dims[k].1[index(c, k)].clone()))
                .collect();
            (coord, allowed.as_ref().is_none_or(|a| a[c]))
        })
        .collect();
    let places = |p: &CoordinatePlacement, coord: &BTreeMap<String, String>| {
        p.coordinate.iter().all(|(k, v)| coord.get(k) == Some(v))
    };
    // Coordinate keys of the invoke's `placement_profiles` (checked at
    // inlining, so at most one places each instance): one that places no
    // kept instance was emptied by `exclude`.
    for p in &matrix.placement {
        if !coordinates.iter().any(|(coord, _)| places(p, coord)) {
            return Err(format!(
                "step `{}`: `placement_profiles` key `{}` places no instance: `exclude` removes \
                 every instance it names",
                step.id, p.key
            ));
        }
    }

    coordinates
        .into_iter()
        .map(|(coord, allowed)| -> Result<StepSpec, String> {
            let suffix = coord
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(",");
            let mut instance = step.clone();
            instance.id = format!("{}[{suffix}]", step.id);
            instance.matrix = None;
            resolve_targets(&mut instance, &coord)?;
            // An instance keeps `allow_failure` where its `when` held, and
            // never the `when` itself.
            instance.allow_failure = match instance.allow_failure.take() {
                Some(a) if allowed => Some(AllowFailure { when: None, ..a }),
                _ => None,
            };
            // An instance a coordinate key names runs on that key's
            // profiles; any other keeps the Step's list (a plain key's).
            if let Some(p) = matrix.placement.iter().find(|p| places(p, &coord)) {
                instance.placement_profiles = PlacementProfiles::List(p.profiles.clone());
            }
            // Merge onto any coordinate the step already carries (an invoke
            // step's coordinate propagated onto an inlined library step, ADR-0038)
            // rather than replacing it; for an ordinary step the map starts empty.
            instance.matrix_values.extend(coord.clone());
            // A library Step's `matrix` is its own coordinate only (ADR-0076).
            if let Some(scope) = &mut instance.scope {
                scope.matrix = coord;
            }
            Ok(instance)
        })
        .collect()
}

/// Write the cloud identity targets of `step`, its own and those it names as
/// an invoke step, as the text they are for its coordinate `coord` (empty for
/// a Step with no matrix). A target decides which account a credential is
/// for, so the compiled Pipeline holds it as text that Run creation and a
/// Policy read.
fn resolve_targets(step: &mut StepSpec, coord: &BTreeMap<String, String>) -> Result<(), String> {
    let id = &step.id;
    for i in &mut step.identities {
        if let Some(target) = &mut i.target {
            *target = target_text(target, coord).map_err(|why| {
                format!(
                    "step `{id}`: target of cloud identity `{}` {why}",
                    cel::shown(&i.name)
                )
            })?;
        }
    }
    for (entry, target) in &mut step.targets {
        *target = target_text(target, coord)
            .map_err(|why| format!("step `{id}`: target for `{}` {why}", cel::shown(entry)))?;
    }
    Ok(())
}

/// The cloud identity target `text` names at `coord`: the text itself, or the
/// value of the one matrix dimension it reads. The error is the end of a
/// sentence whose subject is the target.
fn target_text(text: &str, coord: &BTreeMap<String, String>) -> Result<String, String> {
    let (found, unterminated) = cel::scan_interpolations(text);
    let value = if found.is_empty() && unterminated.is_none() {
        text
    } else if let Some(dim) = exact_matrix_dimension(text) {
        coord.get(&dim).map(String::as_str).ok_or_else(|| {
            format!("reads `matrix.{dim}`, and the step has no matrix dimension `{dim}`")
        })?
    } else {
        let reads: Vec<String> = found
            .iter()
            .filter_map(|i| cel::reads(text[i.inner.clone()].trim()).ok())
            .flatten()
            .map(|r| r.var)
            .collect();
        let read = |var: &str| reads.iter().any(|r| r == var);
        return Err(if read("outputs") {
            "reads a step's output, which is not known when the Run is created and checked; \
             write it as text, or as exactly `${{ matrix.<dimension> }}`"
                .to_string()
        } else if read("inputs") {
            "reads an input; write it as text, or as exactly `${{ matrix.<dimension> }}`, so that \
             whoever starts a Run does not choose the account"
                .to_string()
        } else {
            format!(
                "is `{}`; write it as text, or as exactly `${{{{ matrix.<dimension> }}}}`",
                cel::shown(text)
            )
        });
    };
    if is_cloud_identity_target_name(value) {
        Ok(value.to_string())
    } else {
        Err(format!(
            "is `{}`; a target's name is 1-{MAX_CLOUD_IDENTITY_NAME_CHARS} characters of `a-z`, \
             `0-9` and `-`, starting with a letter or digit",
            cel::shown(&value.escape_debug().to_string())
        ))
    }
}

/// A matrix's combinations, for evaluating a predicate over them. A
/// combination is a number: each dimension's value index, in the (sorted)
/// dimension order, the last changing fastest.
struct Space<'a> {
    dims: &'a [(&'a String, &'a Vec<String>)],
    values: &'a [Vec<std::sync::Arc<String>>],
    stride: &'a [usize],
    n: usize,
}

impl Space<'_> {
    /// The value index of dimension `k` in combination `c`.
    fn index(&self, c: usize, k: usize) -> usize {
        (c / self.stride[k]) % self.dims[k].1.len()
    }

    /// Whether the CEL predicate `pred` holds at each combination, for the
    /// combinations where `keep` is true (`false` at every other). Each
    /// dimension is bound as a variable. The predicate is parsed once and
    /// evaluated once per distinct value of the dimensions it reads.
    fn holds(&self, pred: &str, keep: &[bool]) -> Result<Vec<bool>, crate::PipelineError> {
        let dims = self.dims;
        let reads = cel::reads(pred)?;
        let read: BTreeSet<&str> = reads.iter().map(|r| r.var.as_str()).collect();
        let mut fixed = Vec::new();
        let mut varying = Vec::new();
        for (k, (name, v)) in dims.iter().enumerate() {
            if !read.contains(name.as_str()) {
                continue;
            }
            if v.len() == 1 {
                fixed.push((name.as_str(), self.values[k][0].clone()));
            } else {
                varying.push(k);
            }
        }
        // A point: the read dimensions' value indexes, the last fastest.
        let point = |c: usize| {
            varying
                .iter()
                .fold(0usize, |p, &k| p * dims[k].1.len() + self.index(c, k))
        };
        let size: usize = varying.iter().map(|&k| dims[k].1.len()).product();
        let mut wanted = vec![false; size];
        let mut points = Vec::new();
        for c in (0..self.n).filter(|&c| keep[c]) {
            let p = point(c);
            if !wanted[p] {
                wanted[p] = true;
                points.push(p);
            }
        }
        let read_dims: Vec<cel::Dim<'_>> = varying
            .iter()
            .map(|&k| cel::Dim {
                name: dims[k].0,
                values: &self.values[k],
            })
            .collect();
        let results = cel::eval_bool_product(pred, &fixed, &read_dims, &points)?;
        let mut table = vec![false; size];
        for (p, out) in points.into_iter().zip(results) {
            table[p] = out;
        }
        Ok((0..self.n).map(|c| keep[c] && table[point(c)]).collect())
    }
}

/// Why matrix Step `step`'s `skip_when` is refused, when a Step among
/// `steps` needs it (ADR-0094 §5): a need on a matrix Step waits for every
/// instance, and an instance skipped by condition would skip that Step
/// while the other instances ran. `None` when no Step needs it.
pub(crate) fn matrix_skip_when_needed(step: &StepSpec, steps: &[StepSpec]) -> Option<String> {
    let by = steps
        .iter()
        .find(|s| s.id != step.id && s.needs.0.contains(&step.id))?;
    Some(format!(
        "step `{}`: `skip_when` is not allowed on a matrix Step that another Step needs \
         (step `{}` needs it): a need on a matrix Step waits for every instance, and one \
         instance skipped would skip step `{}` while the others ran; put `skip_when` on a gate \
         that needs `{}`",
        step.id, by.id, by.id, step.id
    ))
}

/// What to do about a need that runs no Step, for the messages of
/// [`needs_on_no_instances`] and [`needs_on_no_steps`].
const RUNS_NOTHING_FIX: &str = "change the `exclude` or remove the need, and to run nothing for \
                                some callers of a library, put a `when:` on their invoke";

/// Why each Step among `steps` that needs a matrix Step whose `exclude`
/// removes every combination is refused (ADR-0095 §2), given the instance
/// ids each authored Step expanded into. The need would fan in to nothing:
/// the Step would be reached when the Run starts, and a condition over the
/// matrix Step's instances would read an empty list. A matrix Step with no
/// instances that no Step needs runs nothing, and is left as it is.
///
/// The message names the need as it was written beside the Step: a Step
/// of the Pipeline file that needs invoke `app` names `app`, and the
/// library Step `app/plan` its need was rewritten to.
pub(crate) fn needs_on_no_instances(
    steps: &[StepSpec],
    instances: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    let mut out = Vec::new();
    for step in steps {
        for need in &step.needs.0 {
            if !instances.get(need).is_some_and(Vec::is_empty) {
                continue;
            }
            let written = as_written(&step.id, need);
            out.push(match written == need.as_str() {
                true => format!(
                    "step `{}` needs `{need}`, whose matrix keeps no combination (its `exclude` \
                     removes every one); {RUNS_NOTHING_FIX}",
                    step.id
                ),
                false => format!(
                    "step `{}` needs `{written}`, whose step `{need}` has a matrix that keeps no \
                     combination (its `exclude` removes every one), so `{written}` runs no Step; \
                     {RUNS_NOTHING_FIX}",
                    step.id
                ),
            });
        }
    }
    out
}

/// Why each Step among `steps` that needs an invoke Step which inlines no
/// Step is refused (ADR-0095 §2), given each invoke's Steps (`seam`, empty
/// for one that inlines none): its matrix keeps no combination, or every
/// Step of its library is left out by a matrix of its own. The need would
/// vanish, and the Step start with the Run. `matrixed` are the ids of the
/// invoke Steps with a matrix.
pub(crate) fn needs_on_no_steps(
    steps: &[StepSpec],
    seam: &BTreeMap<String, Vec<String>>,
    matrixed: &BTreeSet<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    for step in steps {
        for need in &step.needs.0 {
            if !seam.get(need).is_some_and(Vec::is_empty) {
                continue;
            }
            let why = match matrixed.contains(need.as_str()) {
                true => "its matrix keeps no combination (its `exclude` removes every one)",
                false => "a matrix in its library keeps no combination, so it inlines no Step",
            };
            out.push(format!(
                "step `{}` needs `{need}`, which runs no Step: {why}; {RUNS_NOTHING_FIX}",
                step.id
            ));
        }
    }
    out
}

/// `need` as it was written beside the Step `reader`: the compiled ids
/// share the invoke prefixes of the scope both were written in, and the
/// next segment of `need` is the Step or invoke written there.
fn as_written<'a>(reader: &str, need: &'a str) -> &'a str {
    let (reader_at, need_at) = (segment_ends(reader), segment_ends(need));
    // The invoke prefixes `reader` was written under.
    let scope = &reader_at[..reader_at.len().saturating_sub(1)];
    let shared = scope
        .iter()
        .zip(&need_at)
        .take_while(|(r, n)| r == n && reader[..**r] == need[..**n])
        .count();
    need_at.get(shared).map_or(need, |&end| &need[..end])
}

/// The end of each `/`-separated segment of a compiled id, a `/` inside
/// `[…]` (a matrix value) not counting.
fn segment_ends(id: &str) -> Vec<usize> {
    let mut depth = 0usize;
    let mut ends = Vec::new();
    for (i, c) in id.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            '/' if depth == 0 => ends.push(i),
            _ => {}
        }
    }
    ends.push(id.len());
    ends
}
