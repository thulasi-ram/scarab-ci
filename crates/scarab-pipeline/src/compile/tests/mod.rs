//! Compile tests: a Pipeline file in, the IR or the diagnostics out. Helpers
//! the topic modules share are here.

#[cfg(test)]
mod build_library;
#[cfg(test)]
mod clone_and_events;
#[cfg(test)]
mod dag;
#[cfg(test)]
mod fields;
#[cfg(test)]
mod interface;
#[cfg(test)]
mod invoke;
#[cfg(test)]
mod library_scope;
#[cfg(test)]
mod matrix_inputs;
#[cfg(test)]
mod results;
#[cfg(test)]
mod retired;
#[cfg(test)]
mod schema;
#[cfg(test)]
mod services;
#[cfg(test)]
mod steps;
#[cfg(test)]
mod triggers;

use super::{
    compile_with_libraries, compile_yaml, compile_yaml_with_libs, InstalledLibrary, Libraries,
};
use crate::diagnostic::PipelineError;
use crate::ir::PipelineIr;
use crate::render;
use crate::render::{Facts, Rendered, Results, Templates};
use crate::step::StepSpec;
use std::collections::BTreeMap;

/// The ids of the Steps of `ir` guarded off under `ctx` with no launch
/// parameters, in Pipeline order ([`GuardedOff::by_when`]).
///
/// [`GuardedOff::by_when`]: crate::GuardedOff::by_when
fn guarded_off(ir: &PipelineIr, ctx: &serde_json::Value) -> Result<Vec<String>, PipelineError> {
    guarded_off_with(ir, ctx, &BTreeMap::new())
}

/// [`guarded_off`] with the launch parameters `params`.
fn guarded_off_with(
    ir: &PipelineIr,
    ctx: &serde_json::Value,
    params: &BTreeMap<String, serde_json::Value>,
) -> Result<Vec<String>, PipelineError> {
    let off = crate::GuardedOff::by_when(ir, ctx, params)?;
    Ok(ir
        .steps
        .iter()
        .filter(|s| off.contains(&s.id))
        .map(|s| s.id.clone())
        .collect())
}

/// The compiled Step `id` of `ir`.
fn step_by_id<'a>(ir: &'a PipelineIr, id: &str) -> &'a StepSpec {
    ir.steps
        .iter()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("no step `{id}`"))
}

fn compile(yaml: &str) -> PipelineIr {
    compile_yaml(yaml).expect("expected valid pipeline")
}

fn errors(yaml: &str) -> Vec<String> {
    match compile_yaml(yaml) {
        Err(PipelineError::Validation(d)) => d,
        other => panic!("expected validation error, got {other:?}"),
    }
}

fn parse_error(yaml: &str) -> String {
    match compile_yaml(yaml) {
        Err(PipelineError::Parse(msg)) => msg,
        other => panic!("expected a parse error, got {other:?}"),
    }
}

// --- invoke / local reuse (ADR-0038) --------------------------------------

/// The `file:` libraries map. Each source is marked `kind: library`
/// (ADR-0076 §2) unless it sets `kind:` itself; [`raw_libs`] does not
/// mark them.
fn libs(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(k, v)| (k.to_string(), as_library(v)))
        .collect()
}

fn raw_libs(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// `src` with `kind: library` added at its own indentation, unless it
/// already sets `kind:`.
fn as_library(src: &str) -> String {
    if src.lines().any(|l| l.trim_start().starts_with("kind:")) {
        return src.to_string();
    }
    let indent: String = src
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.chars().take_while(|c| *c == ' ').collect())
        .unwrap_or_default();
    format!("{indent}kind: library\n{}", src.trim_start_matches('\n'))
}

fn compile_with(yaml: &str, libs: &BTreeMap<String, String>) -> PipelineIr {
    compile_yaml_with_libs(yaml, libs).expect("expected valid pipeline")
}

fn errors_with(yaml: &str, libs: &BTreeMap<String, String>) -> Vec<String> {
    match compile_yaml_with_libs(yaml, libs) {
        Err(PipelineError::Validation(d)) => d,
        other => panic!("expected validation error, got {other:?}"),
    }
}

// --- libraries through `invoke` (ADR-0076 step 1) --------------------------

fn installed(entries: &[(&str, &str, &str)]) -> BTreeMap<String, InstalledLibrary> {
    entries
        .iter()
        .map(|(name, source, content)| {
            (
                name.to_string(),
                InstalledLibrary {
                    content: as_library(content),
                    source: source.to_string(),
                },
            )
        })
        .collect()
}

fn library_errors(yaml: &str, libraries: &Libraries) -> Vec<String> {
    match compile_with_libraries(yaml, libraries) {
        Err(PipelineError::Validation(d)) => d,
        other => panic!("expected validation error, got {other:?}"),
    }
}

/// Launch `step` as the engine does: the one renderer, with the Run's
/// launch parameters and the results of the Step's needs.
fn launch(
    step: &StepSpec,
    params: serde_json::Value,
    results: serde_json::Value,
) -> Result<Rendered, String> {
    launch_with_statuses(step, params, results, serde_json::json!({}))
}

/// [`launch`], with the statuses of the Steps upstream of `step`.
fn launch_with_statuses(
    step: &StepSpec,
    params: serde_json::Value,
    results: serde_json::Value,
    statuses: serde_json::Value,
) -> Result<Rendered, String> {
    let params: BTreeMap<String, serde_json::Value> = serde_json::from_value(params).unwrap();
    let results: Results = serde_json::from_value(results).unwrap();
    let statuses: crate::render::StepStatuses = serde_json::from_value(statuses).unwrap();
    render(
        Templates {
            image: &step.image,
            command: &step.command,
            env: &step.env,
        },
        step.scope.as_ref(),
        &step.matrix_values,
        Facts::Launch {
            params: &params,
            declared: &[],
            results: &results,
            statuses: &statuses,
            event: &serde_json::Map::new(),
        },
    )
}

// --- the build sandbox and registry credential (ADR-0018, 2026-11-12) ---

/// The build library (github.com/scarab-ci/image), the pinned copy.
const BUILD_LIBRARY: &str =
    include_str!("../../../../scarab-testkit/fixtures/libraries/build.yaml");

const BUILD_SOURCE: &str =
    "github.com/scarab-ci/image//build.yaml@1111111111111111111111111111111111111111";

fn with_build_library() -> Libraries {
    Libraries {
        files: BTreeMap::new(),
        installed: installed(&[("scarab-ci::image::build", BUILD_SOURCE, BUILD_LIBRARY)]),
        plugin_gates: Default::default(),
        unusable_plugins: Default::default(),
    }
}

/// A library with a build-like Step, a pushing Step, a Step with its own
/// profiles and a nested invoke, for the per-Step form.
fn per_step_libs() -> BTreeMap<String, String> {
    libs(&[
        (
            ".scarab/lib/p.yaml",
            "steps:\n  - { id: image, image: alpine, command: [echo] }\n  - { id: push, image: alpine, command: [echo], registry_auth: true, needs: [image] }\n  - { id: own, image: alpine, command: [echo], placement_profiles: [amd64] }\n  - { id: inner, invoke: file:.scarab/lib/q.yaml }\n",
        ),
        (
            ".scarab/lib/q.yaml",
            "steps:\n  - { id: leaf, image: alpine, command: [echo] }\n",
        ),
    ])
}

// --- the clone library replaces the clone kind (ADR-0076 §9) ------------

/// A copy of Scarab's clone library, kept as a test fixture.
const CLONE_LIBRARY: &str =
    include_str!("../../../../scarab-testkit/fixtures/libraries/clone.yaml");

/// The clone and build libraries, installed as an org installs them.
fn with_clone_and_build() -> Libraries {
    let mut libraries = with_clone();
    libraries.installed.extend(with_build_library().installed);
    libraries
}

fn with_clone() -> Libraries {
    Libraries {
        files: BTreeMap::new(),
        installed: installed(&[(
            "scarab-ci::source::clone",
            "github.com/scarab-ci/source//clone.yaml@1111111111111111111111111111111111111111",
            CLONE_LIBRARY,
        )]),
        plugin_gates: Default::default(),
        unusable_plugins: Default::default(),
    }
}
