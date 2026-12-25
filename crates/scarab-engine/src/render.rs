//! Render a Step's launch spec (ADR-0041, ADR-0076): gather what its
//! templates read, from the store, and hand them to the one pure renderer,
//! [`scarab_pipeline::render`]. The scheduler calls this right before a
//! launch; the server's debug Pod calls it to start the image the Step ran.

use std::collections::BTreeMap;

use crate::ports::Db;
use crate::{DbError, RunId, StepId, StepRun, StepSpec, StepStatus};

/// `run.steps.<id>.status` for every Step upstream of `step` through
/// `needs` (ADR-0088): `succeeded`, `failed` for an allowed failure, or
/// `skipped`. Any other status is left out, so reading it fails the render.
///
/// `skipped` cannot be reached today. Admission starts a Step only when every
/// direct need is `Succeeded` or an allowed failure, and each of those
/// started under the same rule. A Rerun re-arms the Steps behind the Step it
/// reruns; the one Step it re-arms without the Steps behind it, a Fork Run
/// approval gate, holds every Step behind it until it Succeeds again
/// (`GateHolds::fork_hold`). The arm stays so that a later join rule that
/// starts a Step behind a Skipped one renders it instead of failing.
fn upstream_statuses(step: &StepId, steps: &[StepRun]) -> scarab_pipeline::StepStatuses {
    let by_id: std::collections::HashMap<&StepId, &StepRun> =
        steps.iter().map(|s| (&s.step, s)).collect();
    let mut out = scarab_pipeline::StepStatuses::new();
    let mut seen = std::collections::HashSet::new();
    let mut stack: Vec<&StepId> = by_id
        .get(step)
        .map(|s| s.needs.iter().collect())
        .unwrap_or_default();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(up) = by_id.get(id) else { continue };
        let status = match up.status {
            StepStatus::Succeeded => "succeeded",
            StepStatus::Skipped => "skipped",
            StepStatus::Failed if up.is_allowed_failure() => "failed",
            _ => continue,
        };
        out.insert(id.0.clone(), status.to_string());
        stack.extend(up.needs.iter());
    }
    out
}

/// The results of `needs` a template may read: none of an allowed failure,
/// which publishes none, so `${{ outputs.<id>.<name> }}` of an allowed
/// failure fails the render instead of reading what an earlier Attempt left.
async fn needs_results(
    db: &dyn Db,
    run: &RunId,
    needs: &[StepId],
    steps: &[StepRun],
) -> Result<scarab_pipeline::Results, DbError> {
    let mut results: scarab_pipeline::Results = BTreeMap::new();
    for need in needs {
        if steps
            .iter()
            .any(|s| &s.step == need && s.is_allowed_failure())
        {
            continue;
        }
        let r = db.step_results(run, need).await?;
        if !r.is_empty() {
            results.insert(need.0.clone(), r);
        }
    }
    Ok(results)
}

/// `spec` with its image, command and env rendered for `step` of `run`, and
/// its `SCARAB_PARAM_*` variables added: `Ok(Ok(spec))`. `Ok(Err(reason))`
/// when it does not render (a bad reference, a missing result, a caller's
/// value that fails its input's type or `validate:`), which is the Step's
/// failure, not the store's. `Err` is the store failing.
///
/// Only the results of the Step's own `needs` are read: a template can read
/// nothing else, whatever its scope names.
pub async fn render_launch_spec(
    db: &dyn Db,
    run: &RunId,
    step: &StepId,
    spec: StepSpec,
) -> Result<Result<StepSpec, String>, DbError> {
    // A Run compiled by a newer server may render in a way this one does
    // not know (a scope it cannot read, say): refuse it rather than render
    // it the old way. Every Run this server and its predecessors stored has
    // a version it knows.
    // The version must be a whole number this server knows: `"4"`, `4.0`
    // or `-1` is refused, not read as no version. A stored IR without the
    // field predates it.
    let ir = db.run_ir(run).await?;
    if let Err(why) = known_ir_version(ir.as_ref()) {
        return Ok(Err(why));
    }
    // A spec stored as a `build` Step, a kind the ADR-0018 amendment of
    // 2026-11-12 removed, keeps its old fields only to be refused here, with
    // the replacement the Pipeline check suggests for it. A launch, a retry
    // and a rerun of the Step all come through here.
    if let Some(build) = &spec.build {
        return Ok(Err(
            retired_build_at_launch(db, run, step, build, &spec).await?
        ));
    }
    // A spec stored as a `clone` Step, a kind ADR-0076 §9 removed, decodes
    // with no image and nothing to run instead.
    if spec.image.is_empty() {
        return Ok(Err(
            "this Step has no image to run: it was stored as a `clone` Step, a kind this \
             server no longer runs (ADR-0076 §9); start a new Run, which checks out with \
             `invoke: lib:scarab-ci::source::clone`"
                .to_string(),
        ));
    }
    let (declared, params) = match text_params(ir.as_ref(), db.run_params(run).await?) {
        Ok(read) => read,
        Err(why) => return Ok(Err(why)),
    };
    let event = db.run_event_facts(run).await?;
    let has_template = spec.image.contains("${{")
        || spec.command.iter().any(|c| c.contains("${{"))
        || spec.env.iter().any(|(_, v)| v.contains("${{"));
    let mut results: scarab_pipeline::Results = BTreeMap::new();
    let mut statuses = scarab_pipeline::StepStatuses::new();
    // A Step with no template and no scope reads no result: skip the reads.
    if has_template || spec.scope.is_some() {
        let steps = db.steps_of_run(run).await?;
        let needs = steps
            .iter()
            .find(|s| &s.step == step)
            .map(|s| s.needs.clone())
            .unwrap_or_default();
        results = needs_results(db, run, &needs, &steps).await?;
        statuses = upstream_statuses(step, &steps);
    }
    let rendered = scarab_pipeline::render(
        scarab_pipeline::Templates {
            image: &spec.image,
            command: &spec.command,
            env: &spec.env,
        },
        spec.scope.as_ref(),
        &spec.matrix_values,
        scarab_pipeline::Facts::Launch {
            params: &params,
            declared: &declared,
            results: &results,
            statuses: &statuses,
            event: &event,
        },
    );
    Ok(rendered.map(|r| StepSpec {
        image: r.image,
        command: r.command,
        env: r.env,
        ..spec
    }))
}

/// The Run's declared inputs and its launch parameters as templates and
/// conditions read them: a file input's stored value (`{filename, size,
/// sha256}`) becomes its declared path ([`scarab_pipeline::text_view`], ADR
/// 0096 §1). The declared types also decide which launch parameters may
/// reach a command (ADR-0076, 2026-10-30); an IR whose interface does not
/// read declares none, so no launch parameter reaches a command.
/// `Err(reason)` when a value is still an object: a stored file with no
/// declared file input to give its path, which must never render as JSON.
fn text_params(
    ir: Option<&serde_json::Value>,
    stored: BTreeMap<String, serde_json::Value>,
) -> Result<
    (
        Vec<scarab_pipeline::ParamSpec>,
        BTreeMap<String, serde_json::Value>,
    ),
    String,
> {
    let declared: Vec<scarab_pipeline::ParamSpec> = ir
        .and_then(|ir| ir.get("interface")?.get("inputs").cloned())
        .and_then(|inputs| serde_json::from_value(inputs).ok())
        .unwrap_or_default();
    let params = scarab_pipeline::text_view(&declared, &stored);
    if let Some(name) = params.iter().find(|(_, v)| v.is_object()).map(|(k, _)| k) {
        return Err(format!(
            "launch parameter `{name}` holds a file, but the Run's Pipeline declares no file \
             input `{name}` to give its path"
        ));
    }
    Ok((declared, params))
}

/// `Err(reason)` unless the stored IR's version is a whole number this
/// server knows (an IR without one predates the field). A launch is refused
/// without it, and a running Step's cloud identities are not renewed.
pub fn known_ir_version(ir: Option<&serde_json::Value>) -> Result<(), String> {
    let Some(v) = ir.and_then(|ir| ir.get("ir_version")) else {
        return Ok(());
    };
    let max = scarab_pipeline::IR_VERSION_MAX;
    match v.as_u64() {
        Some(n) if n <= u64::from(max) => Ok(()),
        Some(n) => Err(format!(
            "this Run was compiled for IR version {n}; this server understands versions up \
             to {max}"
        )),
        None => Err(format!(
            "this Run's IR version `{v}` is not a whole number; this server understands \
             versions up to {max}"
        )),
    }
}

/// The compiled IR entry of `step` in `run`'s stored Pipeline.
pub(crate) fn ir_step<'a>(
    ir: &'a serde_json::Value,
    step: &StepId,
) -> Option<&'a serde_json::Value> {
    ir.get("steps")?
        .as_array()?
        .iter()
        .find(|s| s.get("id").and_then(|i| i.as_str()) == Some(step.0.as_str()))
}

/// The inputs of plugin gate `step` of `run` (ADR-0076 §7), rendered once
/// when the gate is reached by the one renderer
/// ([`scarab_pipeline::render_inputs`]) with the Run's stored facts: its
/// launch parameters, its `event` values, the results of the gate's
/// `needs` and the status of each Step upstream of it. `Ok(Err(reason))`
/// when they do not render, which fails the gate; `Err` is the store
/// failing.
pub async fn render_gate_inputs(
    db: &dyn Db,
    run: &RunId,
    step: &StepId,
    needs: &[StepId],
) -> Result<Result<serde_json::Value, String>, DbError> {
    let ir = db.run_ir(run).await?;
    if let Err(why) = known_ir_version(ir.as_ref()) {
        return Ok(Err(why));
    }
    let scope = match ir
        .as_ref()
        .and_then(|ir| ir_step(ir, step))
        .and_then(|s| s.get("scope"))
    {
        Some(raw) => match serde_json::from_value::<scarab_pipeline::Scope>(raw.clone()) {
            Ok(s) => s,
            Err(e) => return Ok(Err(format!("its inputs cannot be read: {e}"))),
        },
        None => return Ok(Err("its inputs are not in the Run's Pipeline".to_string())),
    };
    let params = match text_params(ir.as_ref(), db.run_params(run).await?) {
        Ok((_, params)) => params,
        Err(why) => return Ok(Err(why)),
    };
    let event = db.run_event_facts(run).await?;
    let steps = db.steps_of_run(run).await?;
    let results = needs_results(db, run, needs, &steps).await?;
    let statuses = upstream_statuses(step, &steps);
    Ok(
        scarab_pipeline::render_inputs(&scope, &params, &results, &statuses, &event)
            .map(|inputs| serde_json::Value::Object(inputs.into_iter().collect())),
    )
}

/// Decide `manual` gate `gate`'s `approve_when` `expr` once, when it is
/// reached (ADR-0091 §2), by the one binder
/// ([`scarab_pipeline::decide_condition`]) with the Run's stored facts, as a
/// plugin gate's inputs render: its launch parameters, its `event` values,
/// the results of the gate's `needs`, the status of each Step upstream of
/// it, and the gate's own scope and matrix values from the stored IR.
/// `steps` are the Run's Steps, read with the decision. `Err` is the store
/// failing.
pub(crate) async fn decide_gate_condition(
    db: &dyn Db,
    run: &RunId,
    gate: &StepRun,
    expr: &str,
    steps: &[StepRun],
) -> Result<scarab_pipeline::ConditionDecision, DbError> {
    let not = |reason: String| scarab_pipeline::ConditionDecision {
        approved: false,
        values: BTreeMap::new(),
        reason: Some(reason),
    };
    let ir = db.run_ir(run).await?;
    if let Err(why) = known_ir_version(ir.as_ref()) {
        return Ok(not(why));
    }
    let spec = ir.as_ref().and_then(|ir| ir_step(ir, &gate.step));
    let scope = match spec.and_then(|s| s.get("scope")) {
        Some(raw) => match serde_json::from_value::<scarab_pipeline::Scope>(raw.clone()) {
            Ok(s) => Some(s),
            Err(e) => return Ok(not(format!("its scope cannot be read: {e}"))),
        },
        None => None,
    };
    let matrix_values: BTreeMap<String, String> = spec
        .and_then(|s| s.get("matrix_values"))
        .and_then(|m| serde_json::from_value(m.clone()).ok())
        .unwrap_or_default();
    let params = match text_params(ir.as_ref(), db.run_params(run).await?) {
        Ok((_, params)) => params,
        Err(why) => return Ok(not(why)),
    };
    let event = db.run_event_facts(run).await?;
    let results = needs_results(db, run, &gate.needs, steps).await?;
    let statuses = upstream_statuses(&gate.step, steps);
    // An IR without the field predates it; a known version fits in `u32`.
    let ir_version = ir
        .as_ref()
        .and_then(|ir| ir.get("ir_version")?.as_u64())
        .map_or(scarab_pipeline::IR_VERSION, |v| {
            u32::try_from(v).unwrap_or(u32::MAX)
        });
    Ok(scarab_pipeline::decide_condition(
        expr,
        scope.as_ref(),
        &matrix_values,
        &params,
        &results,
        &statuses,
        &event,
        ir_version,
    ))
}

/// The outputs plugin gate `step` of `run` declares, from its stored IR
/// (ADR-0076 §7). `None` when the step is not a plugin gate there.
pub(crate) async fn gate_declared_outputs(
    db: &dyn Db,
    run: &RunId,
    step: &StepId,
) -> Result<Option<Vec<scarab_pipeline::OutputSpec>>, DbError> {
    let ir = db.run_ir(run).await?;
    Ok(ir
        .as_ref()
        .and_then(|ir| ir_step(ir, step))
        .and_then(|s| s.get("plugin_gate"))
        .and_then(|g| serde_json::from_value::<scarab_pipeline::PluginGateSpec>(g.clone()).ok())
        .map(|g| g.outputs))
}

/// The Pipeline check's answer to a `build:` Step
/// ([`scarab_pipeline::retired_build`]), for a Step stored as one before the
/// kind was removed, followed by what to do with this Run. Its `needs` are
/// the stored ones written back as the Pipeline names them: an inlined
/// `checkout/git` is `checkout`, a matrix copy `test[os=linux]` is `test`.
async fn retired_build_at_launch(
    db: &dyn Db,
    run: &RunId,
    step: &StepId,
    build: &serde_json::Value,
    spec: &StepSpec,
) -> Result<String, DbError> {
    let mut needs: Vec<String> = Vec::new();
    if let Some(stored) = db
        .steps_of_run(run)
        .await?
        .into_iter()
        .find(|s| &s.step == step)
    {
        for need in stored.needs {
            let written = need.0.split(['/', '[']).next().unwrap_or(&need.0);
            if !written.is_empty() && !needs.iter().any(|n| n == written) {
                needs.push(written.to_string());
            }
        }
    }
    let id = step.0.split('[').next().unwrap_or(&step.0);
    let answer = scarab_pipeline::retired_build(&scarab_pipeline::RetiredBuild {
        id,
        build: Some(build),
        needs: &needs,
        when: None,
        timeout: spec.timeout_seconds,
        resources: Some(&spec.resources),
        placement_profiles: &spec.placement_profiles,
    });
    Ok(format!(
        "{answer}\nThis Run was created before the `build` step kind was removed, so its \
         retries and reruns fail the same way; start a new Run once the Pipeline is changed."
    ))
}

/// Why the scheduler may not launch `step` of `run` now because of its
/// `skip_when` (ADR-0094 §4, §9): its reach was never decided, or it
/// skipped the Step, or it had no value. `None` for a Step with no
/// `skip_when`, and for one whose reach was decided and did not skip it.
/// Only the scheduler's launch asks: the Origin panel and a debug attach
/// render a Step whose re-armed reach is not decided yet, and launch
/// nothing.
pub(crate) async fn skip_when_launch_refusal(
    db: &dyn Db,
    run: &RunId,
    step: &StepId,
) -> Result<Option<String>, DbError> {
    let ir = db.run_ir(run).await?;
    let Some(expr) = ir
        .as_ref()
        .and_then(|ir| ir_step(ir, step))
        .and_then(|s| s.get("skip_when")?.as_str())
    else {
        return Ok(None);
    };
    Ok(crate::event::skip_when_refusal(
        &db.events(run).await?,
        step,
        expr,
    ))
}

/// Decide Step `step`'s `skip_when` `expr` once, when it is reached
/// (ADR-0094 §1), by [`scarab_pipeline::decide_skip_when`] with the Run's
/// stored facts, as [`decide_gate_condition`] gathers them, in the scope
/// [`scarab_pipeline::skip_when_scope`] gives: a plugin gate's condition
/// reads its caller's scope, and a Run stored before
/// [`scarab_pipeline::IR_VERSION_MATRIX_LISTS`] reads the `skip_scope`
/// stored beside the condition, where a matrix need is a list, so it keeps
/// the reading it was compiled with. A Run this server does not know the
/// IR version of, or a scope that does not read, decides no value. `steps`
/// are the Run's Steps, read with the decision. `Err` is the store failing.
pub(crate) async fn decide_skip_when(
    db: &dyn Db,
    run: &RunId,
    step: &StepRun,
    expr: &str,
    steps: &[StepRun],
) -> Result<scarab_pipeline::SkipDecision, DbError> {
    let no_value = |reason: String| scarab_pipeline::SkipDecision::Error {
        values: BTreeMap::new(),
        reason,
    };
    let ir = db.run_ir(run).await?;
    if let Err(why) = known_ir_version(ir.as_ref()) {
        return Ok(no_value(why));
    }
    let spec = ir.as_ref().and_then(|ir| ir_step(ir, &step.step));
    let mut scopes = [None, None];
    for (slot, key) in scopes.iter_mut().zip(["skip_scope", "scope"]) {
        if let Some(raw) = spec.and_then(|s| s.get(key)) {
            match serde_json::from_value::<scarab_pipeline::Scope>(raw.clone()) {
                Ok(s) => *slot = Some(s),
                Err(e) => return Ok(no_value(format!("its scope cannot be read: {e}"))),
            }
        }
    }
    let [skip_scope, scope] = scopes;
    let plugin_gate = spec.is_some_and(|s| s.get("plugin_gate").is_some_and(|g| !g.is_null()));
    let matrix_values: BTreeMap<String, String> = spec
        .and_then(|s| s.get("matrix_values"))
        .and_then(|m| serde_json::from_value(m.clone()).ok())
        .unwrap_or_default();
    let params = match text_params(ir.as_ref(), db.run_params(run).await?) {
        Ok((_, params)) => params,
        Err(why) => return Ok(no_value(why)),
    };
    let event = db.run_event_facts(run).await?;
    let results = needs_results(db, run, &step.needs, steps).await?;
    let statuses = upstream_statuses(&step.step, steps);
    Ok(scarab_pipeline::decide_skip_when(
        expr,
        scarab_pipeline::skip_when_scope(skip_scope.as_ref(), scope.as_ref(), plugin_gate),
        &matrix_values,
        &params,
        &results,
        &statuses,
        &event,
    ))
}

/// Each Step's `skip_when` (ADR-0094) in `run`'s stored IR, by step id.
/// Empty for a Run whose Pipeline has none.
pub(crate) fn skip_when_conditions(
    ir: Option<&serde_json::Value>,
) -> std::collections::HashMap<StepId, String> {
    ir.and_then(|ir| ir.get("steps")?.as_array())
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let id = s.get("id")?.as_str()?;
            let expr = s.get("skip_when")?.as_str()?;
            Some((StepId(id.to_string()), expr.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::{
        Attempt, AttemptId, AttemptOutcome, RunId, StepId, StepRun, StepStatus, Timestamp,
    };

    fn step(id: &str, status: StepStatus, needs: &[&str], allowed: bool) -> StepRun {
        StepRun {
            run: RunId("r".into()),
            step: StepId(id.into()),
            status,
            attempts: vec![Attempt {
                id: AttemptId("a1".into()),
                started_at: Timestamp(0),
                failure: None,
                failure_detail: None,
                outcome: AttemptOutcome::Failed,
                exit_code: None,
                allowed_failure: allowed,
            }],
            needs: needs.iter().map(|n| StepId((*n).into())).collect(),
            gate_kind: None,
            check_lane: None,
            key: None,
        }
    }

    /// A Step upstream can be `succeeded`, an allowed failure (`failed`), or
    /// `skipped` (its `when:` was false). Anything else is left out.
    #[test]
    fn upstream_statuses_name_succeeded_failed_and_skipped() {
        let steps = vec![
            step("clone", StepStatus::Succeeded, &[], false),
            step("docs", StepStatus::Skipped, &["clone"], false),
            step("lint", StepStatus::Failed, &["clone"], true),
            step("other", StepStatus::Failed, &[], false),
            step("report", StepStatus::Pending, &["docs", "lint"], false),
        ];
        let got = super::upstream_statuses(&StepId("report".into()), &steps);
        let want: scarab_pipeline::StepStatuses = [
            ("clone", "succeeded"),
            ("docs", "skipped"),
            ("lint", "failed"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(got, want);
    }
}
