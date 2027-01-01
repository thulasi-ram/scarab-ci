//! Compiling a Pipeline file to the IR (ADR-0023): parsing, installed
//! libraries, and the entry points ([`compile_yaml`],
//! [`compile_with_libraries`]).

pub(crate) mod bind;
pub(crate) mod inline;
pub(crate) mod level;
pub(crate) mod library;
pub(crate) mod limits;
pub(crate) mod matrix;
pub(crate) mod permissions;
pub(crate) mod secret_inputs;
#[cfg(test)]
mod tests;

use crate::compile::inline::inline_invokes;
use crate::compile::library::{invoke_of, InvokeTarget};
use crate::compile::limits::{
    ir_too_large, json_len, source_too_large, too_many_steps, MAX_COMPILED_IR_BYTES,
    MAX_COMPILED_STEPS, MAX_SOURCE_BYTES,
};
use crate::compile::matrix::{
    expand_step, matrix_skip_when_needed, needs_on_no_instances, MatrixWork,
};
use crate::diagnostic::PipelineError;
use crate::ir::{
    checked_display_category, requires_refusal, upstream_follows, PipelineIr, PipelineKind,
    Triggers, IR_VERSION_APPROVE_WHEN_OUTPUTS, IR_VERSION_FILE_PARAMS, IR_VERSION_IDENTITY_TARGETS,
    IR_VERSION_INSTANCES, IR_VERSION_LIBRARY_PERMISSIONS, IR_VERSION_MATRIX_LISTS,
    IR_VERSION_PLUGIN_CONNECTIONS, IR_VERSION_SCOPED, IR_VERSION_SECRET_INPUTS,
    IR_VERSION_SECRET_MODIFIER, IR_VERSION_SKIP_WHEN,
};
use crate::params::{Interface, OutputSpec, ParamSpec, ParamType};
use crate::scope::{condition_exprs, InstanceSource, OutputSource, Scope, ScopeInputs};
use crate::step::{exact_input_name, sha256_hex, OriginEntry, PluginGateDef, StepSpec};
use crate::validate::checks::{templates_of, validate_allow_failure, validate_check_lane};
use crate::validate::validate_with;
use crate::{cel, cron};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

/// The pipeline an authored file's `on: upstream:` follows, read from its
/// `on:` block alone ([`triggers_of`]), without compiling it. `None` for a
/// library, a file that does not parse, or one with no `upstream` trigger.
/// Used to find a finished Run's follow-ups without compiling every file.
pub fn upstream_pipeline_of(yaml: &str) -> Option<String> {
    if is_library(yaml) {
        return None;
    }
    let triggers = triggers_of(yaml).ok()?;
    let filter = triggers.0.get("upstream")?;
    upstream_follows(filter).map(|(p, _)| p.to_string())
}

/// The `on: cron:` schedules an authored Pipeline file declares, read from
/// its `on:` block alone ([`triggers_of`]), without compiling it. The
/// schedule index is built from this, so a Pipeline that does not compile
/// still keeps its schedules: each fire compiles it and records the failure.
/// A schedule that does not parse is left out; the compile reports it.
/// Empty for a library or a file that does not parse.
pub fn cron_schedules_of(yaml: &str) -> Vec<String> {
    if is_library(yaml) {
        return Vec::new();
    }
    let Ok(triggers) = triggers_of(yaml) else {
        return Vec::new();
    };
    let mut out: Vec<String> = triggers
        .0
        .get("cron")
        .map(|f| f.schedule.clone())
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| cron::Schedule::parse(s).is_ok())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Compile authored YAML into a validated [`PipelineIr`], with no libraries
/// available — a convenience over [`compile_yaml_with_libs`] for pipelines that
/// use no `invoke:` steps (an invoke would fail to resolve against the empty
/// library map).
pub fn compile_yaml(yaml: &str) -> Result<PipelineIr, PipelineError> {
    compile_yaml_with_libs(yaml, &BTreeMap::new())
}

/// An installed library (ADR-0076 §4) as the caller hands it to the compiler:
/// content already stored in Scarab, never fetched while compiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledLibrary {
    /// The library file's YAML.
    pub content: String,
    /// Where it was installed from, e.g.
    /// `github.com/acme/scarab-libs//deploy-helm.yaml@<commit>`. Recorded in
    /// each inlined Step's [`origin`](StepSpec::origin).
    pub source: String,
    /// The cloud identity the org chose for each entry of the library's
    /// `permissions.cloud_identities` (ADR 0099 §4): entry name to identity
    /// name. An entry the org chose none for is absent.
    pub cloud_identities: BTreeMap<String, String>,
}

/// Everything an `invoke:` may name, pre-fetched by the caller (ADR-0038,
/// ADR-0076 §1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Libraries {
    /// `file:` targets: repo-relative path → source, read at the caller's
    /// ref. [`invoke_refs`] lists the paths to read.
    pub files: BTreeMap<String, String>,
    /// `lib:` targets: `<name>` → the library installed in the
    /// caller's org. A name missing here is "not installed in this org".
    pub installed: BTreeMap<String, InstalledLibrary>,
    /// `plugin:` targets: `<installation>/<gate>` → a gate a plugin
    /// installed in the caller's org declares, for an installation that may
    /// resolve gates (ADR-0076 §7). A name missing here is "not a gate of a
    /// plugin installed in this org".
    pub plugin_gates: BTreeMap<String, PluginGateDef>,
    /// The plugin installations of the caller's org whose gates cannot be
    /// told: `<installation>` → why. A `plugin:` target of one is refused
    /// with that.
    pub unusable_plugins: BTreeMap<String, String>,
}

/// Compile authored YAML into a validated [`PipelineIr`], resolving `invoke:
/// file:` steps against a pre-fetched `{repo-relative path → source}` map and
/// with no installed libraries. A thin wrapper over
/// [`compile_with_libraries`].
pub fn compile_yaml_with_libs(
    yaml: &str,
    libs: &BTreeMap<String, String>,
) -> Result<PipelineIr, PipelineError> {
    compile_libs(
        yaml,
        LibsRef {
            files: libs,
            installed: &BTreeMap::new(),
            plugin_gates: &BTreeMap::new(),
            unusable_plugins: &BTreeMap::new(),
            work: &Default::default(),
        },
    )
}

/// Compile authored YAML into a validated [`PipelineIr`], resolving each
/// `invoke:` against `libraries`: `file:` targets against
/// [`Libraries::files`], `lib:` targets against [`Libraries::installed`]
/// (ADR-0038, ADR-0076).
///
/// Compilation is **pure** (ADR-0031): the caller does the I/O (reading the
/// `file:` libraries at the caller's ref via `ForgePort`, and the org's
/// installed libraries from its store) and passes them in. This function
/// performs no I/O.
///
/// Pipeline: parse → **inline every `invoke:` step** by binding the library's
/// `${{ inputs.* }}` to the caller's `with:` and flattening its steps into the
/// DAG, id-namespaced by the invoke-step id and with `needs` rewritten across
/// the seam → statically expand every matrix into concrete steps (ADR-0023) →
/// fan each `needs` edge onto every expanded instance of its target → run full
/// [`validate`]. All problems are reported together via
/// [`PipelineError::Validation`].
pub fn compile_with_libraries(
    yaml: &str,
    libraries: &Libraries,
) -> Result<PipelineIr, PipelineError> {
    compile_libs(
        yaml,
        LibsRef {
            files: &libraries.files,
            installed: &libraries.installed,
            plugin_gates: &libraries.plugin_gates,
            unusable_plugins: &libraries.unusable_plugins,
            work: &Default::default(),
        },
    )
}

/// A borrowed [`Libraries`], so [`compile_yaml_with_libs`] needs no copy,
/// with what one compile has parsed of them.
#[derive(Clone, Copy)]
struct LibsRef<'a> {
    files: &'a BTreeMap<String, String>,
    installed: &'a BTreeMap<String, InstalledLibrary>,
    plugin_gates: &'a BTreeMap<String, PluginGateDef>,
    unusable_plugins: &'a BTreeMap<String, String>,
    work: &'a std::cell::RefCell<Work>,
}

/// The most bytes of library source one compile reads, counting each
/// library once however often it is invoked.
pub const MAX_LIBRARY_SOURCE_BYTES: usize = 16 << 20;

/// What one compile has done so far, so its work is bounded: each library
/// source it has read, by its target as written (`file:…`, `lib:…`), parsed
/// once however often it is invoked; and the matrices it has expanded.
#[derive(Default)]
struct Work {
    /// The library, its content hash, or why it cannot be used.
    full: BTreeMap<String, Result<(std::rc::Rc<PipelineIr>, String), String>>,
    /// The outputs its interface exposes, if it reads.
    exposed: BTreeMap<String, Option<Vec<String>>>,
    /// The library sources read, counted against
    /// [`MAX_LIBRARY_SOURCE_BYTES`].
    admitted: BTreeSet<String>,
    bytes: usize,
    matrix: MatrixWork,
}

impl Work {
    /// `step`'s matrix instances, counted against this compile's matrix
    /// budget.
    fn expand_step(&mut self, step: &StepSpec) -> Result<Vec<StepSpec>, String> {
        expand_step(step, &mut self.matrix)
    }

    /// The library `written`, with source `src`, parsed once per compile,
    /// and its content hash; or why it cannot be used.
    pub(crate) fn parse(
        &mut self,
        written: &str,
        src: &str,
    ) -> Result<(std::rc::Rc<PipelineIr>, String), String> {
        if let Some(done) = self.full.get(written) {
            return done.clone();
        }
        let done = if !self.admit(written, src) {
            Err(format!(
                "is past the limit on library source: the libraries one Pipeline invokes may \
                 hold {MAX_LIBRARY_SOURCE_BYTES} bytes (16 MiB) in all, each counted once"
            ))
        } else if let Some(why) = requires_refusal(src) {
            // Before the strict parse: a library for a newer Scarab may use
            // syntax this one cannot read.
            Err(why)
        } else {
            scarab_yaml::from_str::<PipelineIr>(src)
                .map_err(|e| format!("failed to parse: {e}"))
                .and_then(|ir| {
                    let secret = ir.interface.inputs.iter().any(|p| p.secret);
                    let old = secret.then(|| secret_inputs::old_declarations(src));
                    match old.filter(|o| !o.is_empty()) {
                        Some(old) => Err(format!("cannot be used: {}", old.join("; "))),
                        None => Ok((std::rc::Rc::new(ir), sha256_hex(src.as_bytes()))),
                    }
                })
        };
        self.full.insert(written.to_string(), done.clone());
        done
    }

    /// The outputs the interface of the library `written` exposes (a
    /// shallow read of its `interface:` only), read once per compile.
    fn exposed(&mut self, written: &str, src: &str) -> Option<Vec<String>> {
        #[derive(Deserialize)]
        struct Shallow {
            #[serde(default)]
            interface: Interface,
        }
        if let Some(done) = self.exposed.get(written) {
            return done.clone();
        }
        let done = self
            .admit(written, src)
            .then(|| scarab_yaml::from_str::<Shallow>(src).ok())
            .flatten()
            .map(|l| l.interface.output_names());
        self.exposed.insert(written.to_string(), done.clone());
        done
    }

    /// Whether the library `written` may be read: it was, or its source
    /// `src` fits under [`MAX_LIBRARY_SOURCE_BYTES`] with those that were.
    fn admit(&mut self, written: &str, src: &str) -> bool {
        if self.admitted.contains(written) {
            return true;
        }
        if self.bytes.saturating_add(src.len()) > MAX_LIBRARY_SOURCE_BYTES {
            return false;
        }
        self.bytes += src.len();
        self.admitted.insert(written.to_string());
        true
    }
}

impl LibsRef<'_> {
    /// The library `written` names, with source `src`, parsed once per
    /// compile, and its content hash; or why it cannot be used ("failed to
    /// parse: …").
    pub(crate) fn parse(
        &self,
        written: &str,
        src: &str,
    ) -> Result<(std::rc::Rc<PipelineIr>, String), String> {
        self.work.borrow_mut().parse(written, src)
    }

    /// The outputs the interface of the library `written` exposes (a
    /// shallow read of its `interface:` only), read once per compile.
    fn exposed(&self, written: &str, src: &str) -> Option<Vec<String>> {
        self.work.borrow_mut().exposed(written, src)
    }

    /// `step`'s matrix instances, counted against this compile's matrix
    /// budget ([`expand_step`]).
    fn expand_step(&self, step: &StepSpec) -> Result<Vec<StepSpec>, String> {
        self.work.borrow_mut().expand_step(step)
    }
}

fn compile_libs(yaml: &str, libs: LibsRef<'_>) -> Result<PipelineIr, PipelineError> {
    if yaml.len() > MAX_SOURCE_BYTES {
        return Err(PipelineError::Validation(vec![source_too_large(
            "the pipeline file",
            yaml.len(),
        )]));
    }
    let authored: PipelineIr =
        scarab_yaml::from_str(yaml).map_err(|e| PipelineError::Parse(e.to_string()))?;

    // A library is only ever inlined (ADR-0076 §2).
    if authored.kind == Some(PipelineKind::Library) {
        return Err(PipelineError::Validation(vec![
            "this file is a library (`kind: library`) and cannot run as a Pipeline; use it \
             from a Pipeline with `invoke: file:<its path>`"
                .to_string(),
        ]));
    }
    if authored.requires.is_some() {
        return Err(PipelineError::Validation(vec![
            "only a library sets `requires` (the Scarab versions it works with); remove it \
             from this Pipeline"
                .to_string(),
        ]));
    }
    if authored.permissions.is_some() {
        return Err(PipelineError::Validation(vec![
            "only a library sets `permissions` (what it asks the org for); remove it from this \
             Pipeline: a Step here names its secrets and cloud identities itself"
                .to_string(),
        ]));
    }

    // Inline `invoke:` steps first (ADR-0038): the result is a flat step list
    // with no invoke steps, over which matrix expansion and validation run
    // unchanged. A library's own matrices thus expand normally.
    // A `build:` Step is refused with its replacement, which names the
    // `needs` as written (`checkout`), not as compiled (`checkout/git`).
    let written_build_needs: BTreeMap<String, Vec<String>> = authored
        .steps
        .iter()
        .filter(|s| s.build.is_some())
        .map(|s| (s.id.clone(), s.needs.0.clone()))
        .collect();
    if authored.interface.inputs.iter().any(|p| p.secret) {
        let old = secret_inputs::old_declarations(yaml);
        if !old.is_empty() {
            return Err(PipelineError::Validation(old));
        }
    }
    let secret_reads = secret_inputs::reads(&authored);
    if !secret_reads.is_empty() {
        return Err(PipelineError::Validation(secret_reads));
    }
    let authored_steps = inline_invokes(&authored.steps, &authored.interface.inputs, libs)
        .map_err(PipelineError::Validation)?;

    let mut diagnostics = Vec::new();
    // Checked here and then left out of the compiled IR: it is no fact of a
    // Run, and a server that predates it can still read the Run.
    if let Some(Err(why)) = authored
        .display_category
        .as_deref()
        .map(checked_display_category)
    {
        diagnostics.push(why);
    }
    let mut expanded: Vec<StepSpec> = Vec::new();
    // authored step id -> the concrete instance ids it expanded into.
    let mut instances: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // authored id of a matrix Step -> each instance and its own coordinate,
    // in expansion order.
    let mut matrixed: BTreeMap<String, Vec<InstanceSource>> = BTreeMap::new();
    // authored id -> the `origin` of the Step that wrote it. Two Steps of
    // one id from different places (a Pipeline Step and a library's, or two
    // libraries') would share every reference to that id, so they are
    // refused; two of one place keep the earlier behaviour (the later
    // expansion shadows, and duplicate instance ids are caught by
    // validate()).
    let mut origins: BTreeMap<&str, &Vec<OriginEntry>> = BTreeMap::new();

    // The stored size of `expanded` so far: each instance is about the size
    // of the Step it was expanded from.
    let mut bytes: usize = 0;
    for step in &authored_steps {
        match origins.get(step.id.as_str()) {
            Some(earlier) if **earlier != step.origin => {
                diagnostics.push(format!("duplicate step id `{}`", step.id));
                continue;
            }
            Some(_) => {}
            None => {
                origins.insert(step.id.as_str(), &step.origin);
            }
        }
        // Checked before the matrix expands: an instance keeps no `when`,
        // and may keep no `allow_failure`.
        validate_allow_failure(step, &mut diagnostics);
        // Here too, so a matrix Step is told once and not per instance.
        validate_check_lane(step, &mut diagnostics);
        match libs.expand_step(step) {
            Ok(concrete) => {
                let ids = concrete.iter().map(|s| s.id.clone()).collect();
                if let Some(m) = &step.matrix {
                    let list = concrete
                        .iter()
                        .map(|c| InstanceSource {
                            step: c.id.clone(),
                            matrix: c
                                .matrix_values
                                .iter()
                                .filter(|(k, _)| m.dimensions.contains_key(*k))
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect(),
                        })
                        .collect();
                    matrixed.insert(step.id.clone(), list);
                }
                // A duplicate authored id of one origin shadows an earlier
                // expansion; the resulting duplicate concrete ids are caught
                // by validate().
                instances.insert(step.id.clone(), ids);
                let each = json_len(step, MAX_COMPILED_IR_BYTES).unwrap_or(usize::MAX);
                bytes = bytes.saturating_add(each.saturating_mul(concrete.len()));
                expanded.extend(concrete);
                if expanded.len() > MAX_COMPILED_STEPS {
                    diagnostics.push(too_many_steps(&format!("step `{}`", step.id)));
                    break;
                }
                if bytes > MAX_COMPILED_IR_BYTES {
                    diagnostics.push(ir_too_large(&format!("step `{}`", step.id)));
                    break;
                }
            }
            Err(msg) => diagnostics.push(msg),
        }
    }

    // A matrix Step that another Step needs takes no `skip_when` (ADR-0094
    // §5). A plugin gate's matrix expanded as it was inlined, and was
    // checked there.
    diagnostics.extend(
        authored_steps
            .iter()
            .filter(|s| s.matrix.is_some() && s.skip_when.is_some())
            .filter_map(|s| matrix_skip_when_needed(s, &authored_steps)),
    );
    // A need on a matrix Step that keeps no combination (ADR-0095 §2).
    diagnostics.extend(needs_on_no_instances(&authored_steps, &instances));

    if !diagnostics.is_empty() {
        return Err(PipelineError::Validation(diagnostics));
    }

    // Rewrite needs: a dependency on an authored step becomes a dependency on
    // every concrete instance of it (fan-in over a matrix). Unknown targets are
    // left untouched so validate() flags them as dangling.
    // Fan an authored-id list onto every concrete instance of each id (matrix
    // fan-in). Unknown targets are left untouched so validate() flags them.
    let fan_in = |ids: &[String]| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for id in ids {
            match instances.get(id) {
                Some(concrete) => {
                    for c in concrete {
                        if !out.contains(c) {
                            out.push(c.clone());
                        }
                    }
                }
                None => {
                    if !out.contains(id) {
                        out.push(id.clone());
                    }
                }
            }
        }
        out
    };
    for step in &mut expanded {
        // Before `needs` fan in: they still name a matrix Step by its id.
        matrix_lists(step, &matrixed);
        step.needs.0 = fan_in(&step.needs.0);
        // A Pipeline Step given a scope (for an invoke's outputs, or for the
        // lists of its matrix needs) reads every other need by its id, as a
        // Step with no scope does, and one leg of a matrix need by the leg's
        // id.
        if let Some(scope) = step.scope.as_mut() {
            if scope.inputs == ScopeInputs::Run {
                for n in &step.needs.0 {
                    scope
                        .outputs
                        .entry(n.clone())
                        .or_insert_with(|| OutputSource::Step(n.clone()));
                }
            }
        }
        // Explicit `inputs:` fan in the same way, so a subset of a matrixed need
        // resolves to that need's instances.
        if let Some(inputs) = &step.inputs {
            step.inputs = Some(fan_in(inputs));
        }
        // A view that names a matrix Step by its id is every leg of it, as a
        // list in expansion order; `needs` above covers each one.
        if let Some(scope) = &mut step.scope {
            instances_view(scope, &matrixed);
        }
    }

    // A Step with a scope renders differently from one without: a server
    // that predates scopes must not launch it (see [`IR_VERSION_SCOPED`]).
    let ir_version = if expanded.iter().any(|s| s.scope.is_some()) {
        authored.ir_version.max(IR_VERSION_SCOPED)
    } else {
        authored.ir_version
    };
    let mut ir = PipelineIr {
        ir_version,
        kind: None,
        requires: None,
        permissions: None,
        name: authored.name,
        display_category: None,
        triggers: authored.triggers,
        concurrency: authored.concurrency,
        environment: authored.environment,
        deploy: authored.deploy,
        retention_profile: authored.retention_profile,
        interface: authored.interface.with_typed_boolean_defaults(),
        budget: authored.budget,
        // Pipeline-level shared services (ADR-0058) are not DAG nodes and are not
        // matrix-expanded — they pass through compilation unchanged.
        services: authored.services,
        steps: expanded,
    };

    if json_len(&ir, MAX_COMPILED_IR_BYTES).is_none() {
        return Err(PipelineError::Validation(vec![ir_too_large(
            "the pipeline",
        )]));
    }
    // Nor may a server that predates instance lists and `join`
    // ([`IR_VERSION_INSTANCES`]) render or evaluate any of it.
    if ir.steps.iter().any(lists_instances) || calls_join(&ir) {
        ir.ir_version = ir.ir_version.max(IR_VERSION_INSTANCES);
    }
    // Nor may a server that cannot decide a `skip_when` (ADR-0094 §9).
    if ir.steps.iter().any(|s| s.skip_when.is_some()) {
        ir.ir_version = ir.ir_version.max(IR_VERSION_SKIP_WHEN);
    }
    // Nor may a server that would approve from a Step that did not succeed
    // (ADR-0095 §7).
    if ir.steps.iter().any(approve_when_reads_outputs) {
        ir.ir_version = ir.ir_version.max(IR_VERSION_APPROVE_WHEN_OUTPUTS);
    }
    // Nor may a server that reads no value where a matrix Step is now a
    // list (ADR-0095 §1).
    if ir.steps.iter().any(reads_matrix_lists) {
        ir.ir_version = ir.ir_version.max(IR_VERSION_MATRIX_LISTS);
    }
    // Nor may a server that cannot decode a file input or place its file.
    if ir.interface.inputs.iter().any(|p| p.is_workspace_file()) {
        ir.ir_version = ir.ir_version.max(IR_VERSION_FILE_PARAMS);
    }
    // Nor may a server that cannot read the connection a plugin gate names
    // (ADR 0097 §2). A gate that names none keeps the version.
    if ir.steps.iter().any(|s| {
        s.plugin_gate
            .as_ref()
            .is_some_and(|g| !g.connections.is_empty())
    }) {
        ir.ir_version = ir.ir_version.max(IR_VERSION_PLUGIN_CONNECTIONS);
    }
    // Nor may a server that does not check the org's choices for a library
    // when its Steps launch (ADR 0099 §7).
    if ir.steps.iter().any(|s| !s.library_requests.is_empty()) {
        ir.ir_version = ir.ir_version.max(IR_VERSION_LIBRARY_PERMISSIONS);
    }
    // Nor may a server that would not read a cloud identity target (ADR 0105).
    if ir.steps.iter().any(|s| {
        s.identities.iter().any(|i| i.target.is_some())
            || s.library_requests.iter().any(|r| r.target.is_some())
    }) {
        ir.ir_version = ir.ir_version.max(IR_VERSION_IDENTITY_TARGETS);
    }
    // Nor may a server that cannot decode a `format:`, on the Pipeline's
    // inputs or on a library's (ADR 0108).
    if ir.interface.inputs.iter().any(|p| p.format.is_some())
        || ir.steps.iter().any(|s| {
            s.scope
                .iter()
                .flat_map(Scope::chain)
                .any(|scope| match &scope.inputs {
                    ScopeInputs::Run => false,
                    ScopeInputs::Bound(b) => b
                        .values()
                        .any(|b| b.param.as_deref().is_some_and(|p| p.format.is_some())),
                })
        })
    {
        ir.ir_version = ir.ir_version.max(IR_VERSION_SECRET_INPUTS);
    }
    // Nor may a server that cannot decode a secret input. A library's or a
    // plugin gate's is bound to one of the Pipeline's (ADR 0109).
    if ir.interface.inputs.iter().any(|p| p.secret) {
        ir.ir_version = ir.ir_version.max(IR_VERSION_SECRET_MODIFIER);
    }
    validate_with(&ir, &written_build_needs).map_err(PipelineError::Validation)?;
    Ok(ir)
}

/// Whether `step` is a gate whose `approve_when` reads `outputs`, itself or
/// through an input a caller's `with:` binds to a template that does
/// ([`condition_exprs`]). One that does not parse counts: the check refuses
/// it later.
fn approve_when_reads_outputs(step: &StepSpec) -> bool {
    let Some(expr) = step.gate.as_ref().and_then(|g| g.approve_when.as_deref()) else {
        return false;
    };
    condition_exprs(expr, step.scope.as_ref())
        .iter()
        .any(|e| cel::reads(e.expr).map_or(true, |reads| reads.iter().any(|r| r.var == "outputs")))
}

/// The names read as lists in the scopes of a Step's chain, by hops out
/// from its own scope ([`matrix_lists`]).
#[derive(Default)]
struct ListReads {
    /// `outputs.<id>` of a matrix Step among the Step's `needs`.
    outputs: BTreeSet<String>,
    /// `run.steps.<id>` of a matrix Step.
    run_steps: BTreeSet<String>,
}

/// Give each scope of `step` whose `inputs` are the Run's the lists of the
/// matrix Steps read there (ADR-0095 §1), each the list of its legs in
/// expansion order: in the Step's own scope `outputs.<id>` of a matrix Step
/// among its `needs` (a read of `outputs` whole or with a computed name
/// counts every one), and in any such scope `run.steps.<id>` of a matrix
/// Step. Such a scope is the Step's own when it is written in the Pipeline
/// file, and the scope of an invoke Step there whose `with:` and
/// `skip_when` a library Step or a plugin gate renders. A Step of the
/// Pipeline file that reads one and has no scope is given one, with its own
/// coordinate; one that reads none keeps its scope, or none, and renders as
/// it did. Run before `needs` fan in, while they name a matrix Step by its
/// id. A caller's `outputs` view, and a library scope, name a matrix Step by
/// its id, which [`instances_view`] lists.
fn matrix_lists(step: &mut StepSpec, matrixed: &BTreeMap<String, Vec<InstanceSource>>) {
    if matrixed.is_empty() {
        return;
    }
    let mut wanted: BTreeMap<usize, ListReads> = BTreeMap::new();
    {
        let chain: Vec<&Scope> = step.scope.iter().flat_map(Scope::chain).collect();
        let matrix_needs: Vec<&String> = step
            .needs
            .0
            .iter()
            .filter(|n| matrixed.contains_key(n.as_str()))
            .collect();
        for w in templates_of(step) {
            let hop = match w.scope {
                None => 0,
                Some(s) if s.inputs != ScopeInputs::Run => continue,
                Some(s) => match chain.iter().position(|c| std::ptr::eq(*c, s)) {
                    Some(hop) => hop,
                    None => continue,
                },
            };
            for expr in w.exprs() {
                let Ok(reads) = cel::reads(expr) else {
                    continue;
                };
                let lists = wanted.entry(hop).or_default();
                for r in reads {
                    match (r.var.as_str(), r.first, r.second) {
                        // A caller's view names what its `with:` reads.
                        ("outputs", _, _) if hop > 0 => {}
                        ("outputs", Some(name), _) => {
                            if matrix_needs.contains(&&name) {
                                lists.outputs.insert(name);
                            }
                        }
                        ("outputs", None, _) => {
                            lists
                                .outputs
                                .extend(matrix_needs.iter().map(|n| (*n).clone()));
                        }
                        ("run", Some(steps), Some(name))
                            if steps == "steps" && matrixed.contains_key(&name) =>
                        {
                            lists.run_steps.insert(name);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    for (hop, lists) in wanted {
        if lists.outputs.is_empty() && lists.run_steps.is_empty() {
            continue;
        }
        if hop == 0 && step.scope.is_none() {
            step.scope = Some(Scope {
                matrix: step.matrix_values.clone(),
                ..Scope::run()
            });
        }
        let Some(scope) = step.scope.as_mut().and_then(|s| s.at_mut(hop)) else {
            continue;
        };
        for name in lists.outputs {
            let legs = matrixed[&name].clone();
            scope.outputs.insert(name, OutputSource::Instances(legs));
        }
        for name in lists.run_steps {
            let legs = matrixed[&name].clone();
            scope.run_lists.insert(name, legs);
        }
    }
}

/// Make each view in `scope`'s chain that names a matrix Step by its
/// authored id (`app/build`) list every leg of it, in expansion order: an
/// `outputs` view becomes [`OutputSource::Instances`], and a `run.steps`
/// view of a library scope moves to [`Scope::run_lists`] (ADR-0085 §3,
/// ADR-0095 §1).
fn instances_view(scope: &mut Scope, matrixed: &BTreeMap<String, Vec<InstanceSource>>) {
    let mut hop = 0;
    while let Some(s) = scope.at_mut(hop) {
        for source in s.outputs.values_mut() {
            if let OutputSource::Step(id) = source {
                if let Some(list) = matrixed.get(id.as_str()) {
                    *source = OutputSource::Instances(list.clone());
                }
            }
        }
        let listed: Vec<String> = s
            .run_steps
            .iter()
            .filter(|(_, id)| matrixed.contains_key(id.as_str()))
            .map(|(name, _)| name.clone())
            .collect();
        for name in listed {
            if let Some(id) = s.run_steps.remove(&name) {
                s.run_lists.insert(name, matrixed[&id].clone());
            }
        }
        hop += 1;
    }
}

/// Whether a scope in `step`'s chain reads a matrix Step as a list where a
/// server before [`IR_VERSION_MATRIX_LISTS`] reads none: `outputs` in a
/// scope whose `inputs` are the Run's, or `run.steps` in any scope.
fn reads_matrix_lists(step: &StepSpec) -> bool {
    step.scope.iter().flat_map(Scope::chain).any(|s| {
        !s.run_lists.is_empty()
            || (s.inputs == ScopeInputs::Run
                && s.outputs
                    .values()
                    .any(|o| matches!(o, OutputSource::Instances(_))))
    })
}

/// Whether a scope in `step`'s chain lists the instances of a matrix Step
/// ([`OutputSource::Instances`]), which only a server that has
/// [`IR_VERSION_INSTANCES`] renders.
fn lists_instances(step: &StepSpec) -> bool {
    step.scope.iter().flat_map(Scope::chain).any(|s| {
        s.outputs
            .values()
            .any(|o| matches!(o, OutputSource::Instances(_)))
    })
}

/// Whether any CEL the compiled Pipeline holds calls `join`, which only a
/// server that has [`IR_VERSION_INSTANCES`] evaluates. Two kinds of place:
///
/// - the fields evaluated whole as one expression, read by their type: a
///   Step's `when:` and its guards, a trigger's `when:`, the `validate:` of
///   the Pipeline's inputs and of each input binding in a Step's scope chain;
/// - every `${{ … }}` of any other string of the IR (image, command, env, a
///   caller's `with:`, `concurrency.group`). A string is never parsed whole
///   here, so text that parses as CEL by accident does not count.
fn calls_join(ir: &PipelineIr) -> bool {
    /// Each distinct string that mentions `join`: a matrix's copies of a
    /// Step, and a library's bindings on each of its Steps, share text.
    fn collect<'a>(v: &'a serde_json::Value, out: &mut BTreeSet<&'a str>) {
        match v {
            serde_json::Value::String(text) if text.contains("join") => {
                out.insert(text);
            }
            serde_json::Value::Array(items) => items.iter().for_each(|x| collect(x, out)),
            serde_json::Value::Object(fields) => fields.values().for_each(|x| collect(x, out)),
            _ => {}
        }
    }
    let mut whole: BTreeSet<&str> = BTreeSet::new();
    whole.extend(ir.triggers.0.values().filter_map(|t| t.when.as_deref()));
    whole.extend(
        ir.interface
            .inputs
            .iter()
            .filter_map(|p| p.validate.as_deref()),
    );
    for step in &ir.steps {
        whole.extend(step.when.as_ref().map(|w| w.0.as_str()));
        whole.extend(step.guards.iter().map(|g| g.when.as_str()));
        for scope in step.scope.iter().flat_map(Scope::chain) {
            if let ScopeInputs::Bound(bindings) = &scope.inputs {
                whole.extend(
                    bindings
                        .values()
                        .filter_map(|b| b.param.as_ref()?.validate.as_deref()),
                );
            }
        }
    }
    if whole
        .into_iter()
        .filter(|e| e.contains("join"))
        .any(|e| cel::calls(e.trim(), "join"))
    {
        return true;
    }
    let Ok(value) = serde_json::to_value(ir) else {
        return false;
    };
    let mut texts = BTreeSet::new();
    collect(&value, &mut texts);
    let any_join = texts.into_iter().any(|text| {
        cel::scan_interpolations(text)
            .0
            .iter()
            .any(|i| cel::calls(text[i.inner.clone()].trim(), "join"))
    });
    any_join
}

/// The repository paths an authored pipeline's `invoke: file:` steps name, so
/// an I/O edge (the server trigger path) can pre-fetch their sources before
/// the pure compile (ADR-0038). Only `file:` targets are read from the
/// repository (ADR-0076 §1); `lib:` and `plugin:` targets are not listed.
/// Returns the normalized, safety-checked repo-relative keys (the keys the
/// compiler looks up in [`Libraries::files`]), in declaration order and
/// de-duplicated.
///
/// Best-effort: yaml that does not parse, and targets that fail the prefix
/// or path-safety check, are silently omitted here — the compiler is the sole
/// authority that turns those into diagnostics. This function only answers
/// "what is safe to fetch?".
pub fn invoke_refs(yaml: &str) -> Vec<String> {
    if yaml.len() > MAX_SOURCE_BYTES {
        return Vec::new();
    }
    let Ok(authored) = scarab_yaml::from_str::<PipelineIr>(yaml) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for step in &authored.steps {
        if let Some(Ok(InvokeTarget::File(key))) = invoke_of(step) {
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }
    out
}

/// Is this authored file a library (`kind: library`, ADR-0076 §2)? A shallow
/// read of the `kind:` field only, so pipeline discovery can skip a library
/// without compiling it. `false` for a file that does not parse: the compile
/// reports that.
pub fn is_library(yaml: &str) -> bool {
    #[derive(Deserialize)]
    struct ShallowKind {
        #[serde(default)]
        kind: Option<PipelineKind>,
    }
    yaml.len() <= MAX_SOURCE_BYTES
        && scarab_yaml::from_str::<ShallowKind>(yaml)
            .is_ok_and(|k| k.kind == Some(PipelineKind::Library))
}

/// For a check with no server (`scarab validate` offline): a stand-in for
/// each `lib:` target that `sources` (the Pipeline and its `file:`
/// libraries) invoke and `installed` does not have. A stand-in declares the
/// inputs the callers pass, as optional strings, and a Step for each output
/// they read (an exposed output names a library Step), so the rest of the
/// Pipeline can be checked; what the library itself
/// checks is not. The names of the targets stood in for are the keys.
pub fn unresolved_library_stubs<'a>(
    sources: impl IntoIterator<Item = &'a str>,
    installed: &BTreeMap<String, InstalledLibrary>,
) -> BTreeMap<String, InstalledLibrary> {
    // name -> (inputs, output names)
    let mut wanted: BTreeMap<String, (BTreeMap<String, ParamSpec>, BTreeSet<String>)> =
        BTreeMap::new();
    for src in sources {
        let Ok(authored) = scarab_yaml::from_str::<PipelineIr>(src) else {
            continue;
        };
        for step in &authored.steps {
            let Some(Ok(InvokeTarget::Lib(name))) = invoke_of(step) else {
                continue;
            };
            if installed.contains_key(&name) {
                continue;
            }
            let entry = wanted.entry(name).or_default();
            entry
                .0
                .extend(stub_inputs(step, &authored.interface.inputs));
            // `outputs.<invoke id>.<name>` read anywhere in the file.
            let needle = format!("outputs.{}.", step.id);
            let mut rest = src;
            while let Some(at) = rest.find(&needle) {
                rest = &rest[at + needle.len()..];
                let out: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                if !out.is_empty() {
                    entry.1.insert(out);
                }
            }
        }
    }
    wanted
        .into_iter()
        .map(|(name, (inputs, outputs))| {
            // An exposed output names a library Step.
            let image = format!("unresolved.invalid/library@sha256:{}", "0".repeat(64));
            let ids: Vec<&str> = if outputs.is_empty() {
                vec!["unresolved"]
            } else {
                outputs.iter().map(String::as_str).collect()
            };
            let steps: Vec<serde_json::Value> = ids
                .iter()
                .map(|id| serde_json::json!({ "id": id, "image": image }))
                .collect();
            let stub = serde_json::json!({
                "kind": "library",
                "interface": {
                    "inputs": inputs.into_values().collect::<Vec<_>>(),
                    "outputs": outputs,
                },
                "steps": steps,
            });
            let content = scarab_yaml::to_string(&stub).unwrap_or_default();
            (
                name,
                InstalledLibrary {
                    content,
                    source: String::new(),
                    cloud_identities: BTreeMap::new(),
                },
            )
        })
        .collect()
}

/// The inputs a stand-in declares for what `step` passes in `with:`: an
/// optional string for each, or for one of the caller's secret inputs, in
/// `declared`, a secret input like it.
fn stub_inputs<'a>(
    step: &'a StepSpec,
    declared: &'a [ParamSpec],
) -> impl Iterator<Item = (String, ParamSpec)> + 'a {
    step.with.iter().map(|(name, raw)| {
        let passed = exact_input_name(raw);
        let secret = declared
            .iter()
            .find(|p| p.secret && Some(&p.name) == passed.as_ref());
        let input = match secret {
            Some(p) => ParamSpec {
                name: name.clone(),
                ..p.clone()
            },
            None => ParamSpec {
                name: name.clone(),
                r#type: ParamType::String,
                required: false,
                default: Some(serde_json::Value::String(String::new())),
                options: None,
                validate: None,
                description: None,
                path: None,
                max_size: None,
                format: None,
                secret: false,
            },
        };
        (name.clone(), input)
    })
}

/// For a check with no server (`scarab validate` offline): a stand-in for
/// each `plugin:` target that `sources` invoke, like
/// [`unresolved_library_stubs`]. A stand-in declares the inputs the callers
/// pass, as optional strings, and a `string` output for each output they
/// read, so the rest of the Pipeline can be checked; the gate's own types are
/// not. The names of the targets stood in for are the keys.
pub fn unresolved_plugin_gate_stubs<'a>(
    sources: impl IntoIterator<Item = &'a str>,
) -> BTreeMap<String, PluginGateDef> {
    let mut wanted: BTreeMap<String, (BTreeMap<String, ParamSpec>, BTreeSet<String>)> =
        BTreeMap::new();
    for src in sources {
        let Ok(authored) = scarab_yaml::from_str::<PipelineIr>(src) else {
            continue;
        };
        for step in &authored.steps {
            let Some(Ok(InvokeTarget::Plugin(name))) = invoke_of(step) else {
                continue;
            };
            let entry = wanted.entry(name).or_default();
            entry
                .0
                .extend(stub_inputs(step, &authored.interface.inputs));
            let needle = format!("outputs.{}.", step.id);
            let mut rest = src;
            while let Some(at) = rest.find(&needle) {
                rest = &rest[at + needle.len()..];
                let out: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                if !out.is_empty() {
                    entry.1.insert(out);
                }
            }
        }
    }
    wanted
        .into_iter()
        .map(|(name, (inputs, outputs))| {
            let def = PluginGateDef {
                interface: Interface {
                    inputs: inputs.into_values().collect(),
                    outputs: outputs.into_iter().map(OutputSpec::named).collect(),
                },
                manifest_sha256: "0".repeat(64),
                connection_slots: None,
            };
            (name, def)
        })
        .collect()
}

/// Check that `content` can be installed as `lib:<qualified>` (ADR-0076 §4):
/// it is a library (`kind: library`, no `on:`), it is closed (it invokes only
/// `lib:` and `plugin:` targets), every `lib:` it invokes is in `installed`,
/// and it compiles when invoked. Each input the library requires with no
/// default is bound to a template, as a caller's `${{ … }}` would be, so the
/// check needs no values for them; defaults are checked as written. A file
/// input is bound to a file input of the check's own Pipeline.
///
/// `installed` is the org's other installations; `content` is checked under
/// `qualified` in their place, so an upgrade is checked against the rest of
/// the org as it is.
pub fn check_installed_library(
    qualified: &str,
    content: &str,
    installed: &BTreeMap<String, InstalledLibrary>,
) -> Result<(), Vec<String>> {
    if content.len() > MAX_SOURCE_BYTES {
        return Err(vec![source_too_large("the library", content.len())]);
    }
    if let Some(why) = requires_refusal(content) {
        return Err(vec![format!("library `{qualified}` {why}")]);
    }
    let lib: PipelineIr = scarab_yaml::from_str(content)
        .map_err(|e| vec![format!("the library failed to parse: {e}")])?;
    if lib.kind != Some(PipelineKind::Library) {
        return Err(vec![
            "the file is not a library; a library starts with `kind: library`".to_string(),
        ]);
    }
    let mut inputs = Vec::new();
    let mut with = serde_json::Map::new();
    for p in &lib.interface.inputs {
        if p.required && p.default.is_none() {
            // A file input binds only a file input of its caller (ADR 0096
            // §4). One byte is the smallest limit, so no library input's
            // `max_size`, here or in a library it invokes, is below it.
            inputs.push(if p.secret {
                // Nor does a secret input bind anything but a secret input
                // of the same type and format (ADR 0109).
                serde_json::json!({
                    "name": p.name, "type": p.r#type, "secret": true, "format": p.format,
                })
            } else if p.r#type == ParamType::File {
                serde_json::json!({
                    "name": p.name,
                    "type": "file",
                    "path": format!("library-check/{}.in", p.name),
                    "required": true,
                    "max_size": 1,
                })
            } else {
                serde_json::json!({ "name": p.name, "type": "string" })
            });
            with.insert(
                p.name.clone(),
                serde_json::Value::String(format!("${{{{ inputs.{} }}}}", p.name)),
            );
        }
    }
    // Invoked from a Pipeline that names an Environment, as a caller whose
    // Steps read secrets must: a library Step may declare `secrets:`.
    let wrapper = serde_json::json!({
        "environment": "library-check",
        "interface": { "inputs": inputs },
        "steps": [{ "id": "library", "invoke": format!("lib:{qualified}"), "with": with }],
    });
    let yaml = scarab_yaml::to_string(&wrapper).map_err(|e| vec![e.to_string()])?;
    let mut all = installed.clone();
    all.insert(
        qualified.to_string(),
        InstalledLibrary {
            content: content.to_string(),
            source: String::new(),
            cloud_identities: BTreeMap::new(),
        },
    );
    match compile_with_libraries(
        &yaml,
        &Libraries {
            files: BTreeMap::new(),
            installed: all,
            plugin_gates: Default::default(),
            unusable_plugins: Default::default(),
        },
    ) {
        Ok(_) => Ok(()),
        Err(PipelineError::Validation(d)) => Err(d),
        Err(e) => Err(vec![e.to_string()]),
    }
}

/// What a list of a repository's pipelines needs of one file ([`catalog_of`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CatalogFacts {
    pub triggers: Triggers,
    /// Its `name:`, if it sets one.
    pub name: Option<String>,
    /// Its `display_category:`, if it sets one the compile accepts.
    pub display_category: Option<String>,
}

/// A lightweight read of an authored pipeline (ADR-0043 catalog). Parses
/// **just the trigger block and the two names a list shows** — no `invoke:`
/// pre-fetch, no matrix expansion, no full compile — so the manual-dispatch
/// catalog can list what a ref exposes cheaply, deferring the (lib-prefetch +
/// compile) cost to the on-selection [`compile_yaml_with_libs`] interface
/// read. The pipeline→trigger mapping is thus knowable from a single file
/// read: a catalog entry reports `manual`/`api` from
/// `triggers.0.contains_key(..)`. A malformed file surfaces as
/// [`PipelineError::Parse`], which the caller marks per-file rather than
/// failing the whole listing.
///
/// A `name:` or `display_category:` that cannot be used is left out, not an
/// error: the compile reports it, and until then the pipeline stays in the
/// list.
pub fn catalog_of(yaml: &str) -> Result<CatalogFacts, PipelineError> {
    /// Every other field (`steps`, `interface`, …) is ignored, so this never
    /// needs the libraries a full compile would.
    #[derive(Deserialize)]
    struct Shallow {
        #[serde(default, rename = "on")]
        on: Triggers,
        #[serde(default)]
        name: Option<serde_json::Value>,
        #[serde(default)]
        display_category: Option<serde_json::Value>,
    }
    if yaml.len() > MAX_SOURCE_BYTES {
        return Err(PipelineError::Validation(vec![source_too_large(
            "the pipeline file",
            yaml.len(),
        )]));
    }
    let read =
        scarab_yaml::from_str::<Shallow>(yaml).map_err(|e| PipelineError::Parse(e.to_string()))?;
    Ok(CatalogFacts {
        triggers: read.on,
        name: read
            .name
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        display_category: read
            .display_category
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .and_then(|c| checked_display_category(c).ok())
            .map(str::to_string),
    })
}

/// The `on:` block of an authored pipeline, read as [`catalog_of`] reads it.
pub fn triggers_of(yaml: &str) -> Result<Triggers, PipelineError> {
    catalog_of(yaml).map(|c| c.triggers)
}
