//! What a library Step's `${{ … }}` templates read (ADR-0076): its own
//! **scope**.
//!
//! A library invocation is a scope, the way a Terraform module or a Go
//! template call is. Inside a library Step, `inputs` is that invocation's
//! bound inputs, `outputs` is a view of the library's own Steps, and `matrix`
//! is the Step's own coordinate. A library never sees the caller's `matrix`
//! or the Run's launch parameters; a caller passes what a library needs
//! through `with:`.
//!
//! A `with:` value is a typed literal, or the caller's template. A template is
//! a closure: it is rendered in the **caller's** scope ([`Scope::caller`])
//! when the Step launches, then converted to the input's declared type and
//! checked against its `validate:`. Nothing here is ever pasted into another
//! template's text, and rendered output is never parsed again.
//!
//! The compiler writes a [`Scope`] on each inlined Step; the engine stores it
//! with the Step's launch spec, so a rerun, retry or restart renders the same
//! way. A Step without a scope (written in the Pipeline file itself) renders
//! as it always has: `inputs` is the Run's launch parameters, `outputs` the
//! results of its direct `needs`. A Step of the Pipeline file that reads a
//! matrix Step as a list (ADR-0095 §1) gets a scope whose `inputs` are the
//! Run's, which holds the list beside each need by its id.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::cel;
use crate::params::{ParamSpec, ParamType};

/// Where a value that a template reads comes from (ADR-0076), for the checks
/// that treat a value from outside differently from the Pipeline's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ValueSource {
    /// Written in the Pipeline or a library file: a literal, a `matrix`
    /// coordinate, a literal `with:` value or an input's default.
    Pipeline,
    /// From outside those files: a Run's launch parameters, which whoever
    /// dispatches the Run supplies, a Step's results, a trigger event's
    /// fields, and a library input whose caller's `with:` template reads any
    /// of these, however many callers out.
    Outside,
}

/// The names a Step's templates read, and where each value comes from.
///
/// Every field is checked on read (`deny_unknown_fields`): a scope written by
/// a newer server, with a field this one does not understand, fails to load
/// instead of rendering without it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    /// What `inputs` is.
    pub inputs: ScopeInputs,
    /// What `outputs.<name>` is, for each name the scope's templates read.
    /// A name that is not here is not readable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outputs: BTreeMap<String, OutputSource>,
    /// What `matrix` is: this Step's own coordinate (for a caller scope, the
    /// coordinate of the invoke Step that wrote the `with:`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub matrix: BTreeMap<String, String>,
    /// The scope the [`BoundValue::Template`] values in `inputs` render in:
    /// the scope of the invoke Step that wrote them. `None` for a scope whose
    /// `inputs` are the Run's launch parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<Box<Scope>>,
    /// What `run.steps.<name>` is in a library scope, for each name its
    /// templates read: the compiled id of that Step of the library. A scope
    /// whose `inputs` are the Run's reads Step ids as compiled
    /// ([`status_step`](Self::status_step)).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub run_steps: BTreeMap<String, String>,
    /// What `run.steps.<name>` is when it names a matrix Step (ADR-0095
    /// §1): the list of its legs in expansion order, each `{matrix,
    /// status}`. A name here is read only as a list; one leg stays readable
    /// by its id. Since [`crate::IR_VERSION_MATRIX_LISTS`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub run_lists: BTreeMap<String, Vec<InstanceSource>>,
}

/// Whether a Step with this scope reads the Run's launch parameters: a Step
/// written in the Pipeline file (no scope, or a scope whose `inputs` are the
/// Run's). Such a Step gets every file input's file at its declared path
/// (ADR 0096); a library Step gets only the files its own `with:` binds
/// ([`file_placements`]). Never test `scope.is_none()` alone: a
/// Pipeline-file Step that reads a matrix list has a scope too.
pub fn reads_run_inputs(scope: Option<&Scope>) -> bool {
    scope.is_none_or(|s| s.inputs == ScopeInputs::Run)
}

/// What `inputs` means in a [`Scope`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ScopeInputs {
    /// The Run's launch parameters: the scope of a Step written in the
    /// Pipeline file.
    Run,
    /// A library invocation's inputs, each bound by the caller's `with:` or
    /// the input's default.
    Bound(BTreeMap<String, Binding>),
}

/// Where the value of `outputs.<name>` comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum OutputSource {
    /// The results of the Step with this id.
    Step(String),
    /// An invoke's exposed outputs (ADR-0041 §2): `outputs.<name>.<out>` is
    /// the result `<out>` of the Step mapped to `<out>`.
    Invoke(BTreeMap<String, String>),
    /// Every instance (leg) of a matrix Step of the same library, or of
    /// the Pipeline file in a scope whose `inputs` are the Run's, in
    /// expansion order: `outputs.<name>` is a list with one entry per
    /// instance, `{"matrix": {<dim>: <value>, …}, "results": {<result>: …},
    /// "status": <status>}`. An instance that published no results has
    /// `"results": {}`. Since [`crate::IR_VERSION_INSTANCES`] in a library,
    /// and [`crate::IR_VERSION_MATRIX_LISTS`] in the Pipeline file.
    Instances(Vec<InstanceSource>),
}

/// One instance of a matrix Step, as [`OutputSource::Instances`] lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceSource {
    /// The instance's Step id (`app/build[arch=linux/amd64]`).
    pub step: String,
    /// Its own coordinate: the matrix Step's dimensions and this
    /// instance's values.
    pub matrix: BTreeMap<String, String>,
}

/// One bound input of a library invocation.
///
/// Stored on every Step the invocation inlines, so it holds only what
/// rendering needs: no description, and no declaration at all for a value
/// already checked when the Pipeline compiled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    /// For a [`BoundValue::Template`], the input as the library declares it,
    /// without its description or default: its type, `options` and
    /// `validate:`, which the template's value is checked against at launch.
    /// `None` for a [`BoundValue::Literal`], converted and checked already. A
    /// template without one does not render.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub param: Option<Box<ParamSpec>>,
    pub value: BoundValue,
}

impl Binding {
    /// A literal `with:` value or default, converted and checked already.
    pub fn literal(value: serde_json::Value) -> Self {
        Binding {
            param: None,
            value: BoundValue::Literal(value),
        }
    }

    /// A caller's template, checked against `param` when it renders. Only
    /// the parts of `param` that check a value are kept.
    pub fn template(template: String, param: &ParamSpec) -> Self {
        Binding {
            param: Some(Box::new(ParamSpec {
                name: param.name.clone(),
                r#type: param.r#type,
                required: true,
                default: None,
                options: param.options.clone(),
                validate: param.validate.clone(),
                description: None,
                path: None,
                max_size: None,
                format: param.format,
                secret: false,
            })),
            value: BoundValue::Template(template),
        }
    }

    /// A library `type: file` input bound to one of the Run's file inputs.
    pub fn file(placement: FilePlacement) -> Self {
        Binding {
            param: None,
            value: BoundValue::File(placement),
        }
    }

    /// A secret input of a library or a plugin gate bound to the Run's secret
    /// input `input`.
    pub fn secret(input: impl Into<String>) -> Self {
        Binding {
            param: None,
            value: BoundValue::Secret(input.into()),
        }
    }
}

/// The value of a [`Binding`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BoundValue {
    /// A value known when the Pipeline compiled: a caller's literal or the
    /// input's default, already converted to the declared type and checked.
    Literal(serde_json::Value),
    /// The caller's template, rendered in [`Scope::caller`] when the Step
    /// launches. An exact `${{ e }}` gives `e`'s typed value; any other
    /// template gives text.
    Template(String),
    /// A library `type: file` input bound to the caller's file input,
    /// followed through every caller to the Run's file input (ADR 0096 §4).
    /// It is never CEL: its value is the library's `path`, and the Step
    /// receives the Run's file at that path. Since
    /// [`crate::IR_VERSION_FILE_PARAMS`].
    File(FilePlacement),
    /// A secret input bound to the caller's, followed through every caller to
    /// the Run's secret input of this name (ADR 0109). It holds the name and
    /// never the value, and no expression reads it. Since
    /// [`crate::IR_VERSION_SECRET_MODIFIER`].
    Secret(String),
}

/// The stored input of a plugin gate that stands for a secret: the name of
/// the Run's secret input and nothing of its value. Every other stored input
/// is a string, a boolean or a number.
const SECRET_REFERENCE_KEY: &str = "secret_input";

/// What a plugin gate's stored inputs hold in place of the Run's secret input
/// `input` ([`BoundValue::Secret`]).
pub(crate) fn secret_reference(input: &str) -> serde_json::Value {
    serde_json::json!({ SECRET_REFERENCE_KEY: input })
}

/// The Run's secret input that `stored`, one of a plugin gate's stored
/// inputs, stands for.
pub fn referenced_secret(stored: &serde_json::Value) -> Option<&str> {
    stored.as_object()?.get(SECRET_REFERENCE_KEY)?.as_str()
}

/// Where one of the Run's file inputs lands for a Step (ADR 0096 §4): the
/// Run's file input `input`, at `path` in the Workspace. A Step written in
/// the Pipeline file gets each file input at the path the interface
/// declares; a library Step gets the file at the path its own input
/// declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilePlacement {
    input: String,
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_size: Option<u64>,
}

impl FilePlacement {
    /// The Run's file input `input` at `path`. `max_size` is the smallest
    /// limit a library input on the way sets, if any sets one.
    pub fn new(input: impl Into<String>, path: impl Into<String>, max_size: Option<u64>) -> Self {
        FilePlacement {
            input: input.into(),
            path: path.into(),
            max_size,
        }
    }

    /// The name of the Run's file input, as the Pipeline declares it.
    pub fn input(&self) -> &str {
        &self.input
    }

    /// Where the file lands, relative to the Workspace root.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The most bytes a library input on the way takes, when one sets
    /// `max_size:`. `None` for the Pipeline's own placement.
    pub fn max_size(&self) -> Option<u64> {
        self.max_size
    }
}

/// The Run-level files a Step with `scope` receives, ordered by path, then
/// input. A Step written in the Pipeline file gets every file input in
/// `declared` (the interface's inputs) at its declared path. A library Step
/// gets each of its own inputs bound to a file, in its own scope only, never
/// a caller's.
pub fn file_placements(scope: Option<&Scope>, declared: &[ParamSpec]) -> Vec<FilePlacement> {
    let mut out: Vec<FilePlacement> = if reads_run_inputs(scope) {
        declared
            .iter()
            .filter(|p| p.is_workspace_file())
            .filter_map(|p| Some(FilePlacement::new(&p.name, p.path.as_deref()?, None)))
            .collect()
    } else {
        scope
            .map(|s| {
                file_bindings(s)
                    .into_iter()
                    .map(|(_, p)| p.clone())
                    .collect()
            })
            .unwrap_or_default()
    };
    out.sort_by(|a, b| (&a.path, &a.input).cmp(&(&b.path, &b.input)));
    out.dedup_by(|a, b| a.path == b.path && a.input == b.input);
    out
}

/// A library scope's own inputs bound to a file, by the library's own input
/// name. Empty for a scope whose `inputs` are the Run's.
pub(crate) fn file_bindings(scope: &Scope) -> Vec<(&str, &FilePlacement)> {
    match &scope.inputs {
        ScopeInputs::Run => Vec::new(),
        ScopeInputs::Bound(bindings) => bindings
            .iter()
            .filter_map(|(name, b)| match &b.value {
                BoundValue::File(p) => Some((name.as_str(), p)),
                _ => None,
            })
            .collect(),
    }
}

/// A `when:` that decides whether an inlined Step or gate runs, evaluated when
/// the Run is created (ADR-0076): the library Step's own `when`, and the
/// `when` of each invoke Step it was inlined through. Each reads the scope it
/// was written in, named by its distance from the Step's own scope, so the
/// two never share text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Guard {
    /// Where the expression was written, in callers out from the Step's
    /// [`scope`](crate::StepSpec::scope): `0` is the library Step's own
    /// `when`; `n` is the `when` of the invoke Step `n` levels out, read in
    /// that invoke Step's scope.
    pub caller_hops: usize,
    /// The CEL expression.
    pub when: String,
}

impl Scope {
    /// The scope of a Step written in the Pipeline file: `inputs` are the
    /// Run's launch parameters.
    pub fn run() -> Self {
        Scope {
            inputs: ScopeInputs::Run,
            outputs: BTreeMap::new(),
            matrix: BTreeMap::new(),
            caller: None,
            run_steps: BTreeMap::new(),
            run_lists: BTreeMap::new(),
        }
    }

    /// The compiled id of the Step that `run.steps.<name>` names in this
    /// scope: `name` itself when `inputs` are the Run's, else the library
    /// Step it was mapped to. `None` when the scope cannot read it.
    pub fn status_step<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        match &self.inputs {
            ScopeInputs::Run => Some(name),
            ScopeInputs::Bound(_) => self.run_steps.get(name).map(String::as_str),
        }
    }

    /// The compiled ids of the Steps whose Results a read of
    /// `outputs.<name>.<field>` takes in this scope (ADR-0095 §3): the Step
    /// `name` maps to, every instance of a matrix Step, or the Step an
    /// invoke's exposed output `field` comes from. `name` or `field` is
    /// `None` when the read does not name it as a constant, and then every
    /// Step it could be counts. A name the scope has no view of is returned
    /// as it is: a compiled id in a scope whose `inputs` are the Run's, and
    /// in a library scope a name the compiler refuses, which then names no
    /// Step that succeeded.
    pub(crate) fn output_steps<'a>(
        &'a self,
        name: Option<&'a str>,
        field: Option<&str>,
    ) -> Vec<&'a str> {
        let sources: Vec<&OutputSource> = match name {
            Some(n) => match self.outputs.get(n) {
                Some(source) => vec![source],
                None => return vec![n],
            },
            None => self.outputs.values().collect(),
        };
        sources
            .into_iter()
            .flat_map(|source| -> Vec<&str> {
                match source {
                    OutputSource::Step(id) => vec![id],
                    OutputSource::Invoke(exposed) => match field.and_then(|f| exposed.get(f)) {
                        Some(id) => vec![id],
                        None => exposed.values().map(String::as_str).collect(),
                    },
                    OutputSource::Instances(list) => list.iter().map(|i| i.step.as_str()).collect(),
                }
            })
            .collect()
    }

    /// This scope and each scope it was called from, innermost first.
    pub fn chain(&self) -> impl Iterator<Item = &Scope> {
        std::iter::successors(Some(self), |s| s.caller.as_deref())
    }

    /// The scope `hops` callers out from this one (`0` is this scope).
    pub fn at(&self, hops: usize) -> Option<&Scope> {
        self.chain().nth(hops)
    }

    /// Mutable form of [`at`](Self::at).
    pub(crate) fn at_mut(&mut self, hops: usize) -> Option<&mut Scope> {
        let mut cur = Some(self);
        for _ in 0..hops {
            cur = cur.and_then(|s| s.caller.as_deref_mut());
        }
        cur
    }
}

/// One CEL expression a condition evaluates, and the scope it reads in:
/// the condition itself, or a `${{ … }}` of a caller's `with:` template
/// bound to an input it reads ([`condition_exprs`]).
#[derive(Clone, Copy)]
pub(crate) struct ConditionExpr<'a> {
    pub expr: &'a str,
    pub scope: Option<&'a Scope>,
    /// Read through an input that a caller's `with:` binds to a template.
    pub through_with: bool,
}

/// Every expression a condition `expr`, read in `scope`, evaluates: `expr`
/// itself, then for each input it reads that a caller's `with:` binds to a
/// template, each `${{ … }}` of that template in the caller's scope, and so
/// on out through every caller. A read of `inputs` whole, with a computed
/// key, or in an expression that does not parse reaches every binding. A
/// read of `outputs` in any of them is a read of the condition's: a gate
/// whose `approve_when` reads `inputs.clean`, bound to
/// `${{ !has(outputs.scan.vulns) }}`, decides from `scan` (ADR-0095 §3).
pub(crate) fn condition_exprs<'a>(
    expr: &'a str,
    scope: Option<&'a Scope>,
) -> Vec<ConditionExpr<'a>> {
    let mut out = vec![ConditionExpr {
        expr,
        scope,
        through_with: false,
    }];
    let mut next = 0;
    while let Some(&ConditionExpr { expr, scope, .. }) = out.get(next) {
        next += 1;
        let Some(Scope {
            inputs: ScopeInputs::Bound(bindings),
            caller: Some(caller),
            ..
        }) = scope
        else {
            continue;
        };
        let reads = cel::reads(expr).ok();
        let reads_input = |name: &str| {
            reads.as_ref().is_none_or(|reads| {
                reads
                    .iter()
                    .any(|r| r.var == "inputs" && r.first.as_deref().is_none_or(|n| n == name))
            })
        };
        for (name, binding) in bindings {
            let BoundValue::Template(template) = &binding.value else {
                continue;
            };
            if !reads_input(name) {
                continue;
            }
            for i in cel::scan_interpolations(template).0 {
                out.push(ConditionExpr {
                    expr: template[i.inner].trim(),
                    scope: Some(caller),
                    through_with: true,
                });
            }
        }
    }
    out
}

/// What a read of the template root `run` names: the Step id in
/// `run.steps.<id>.status`, the only value `run` has, or why the read is not
/// of that form. `None` for a read of any other root.
pub(crate) fn status_read(r: &cel::Read) -> Option<Result<&str, String>> {
    if r.var != "run" {
        return None;
    }
    Some(
        match (r.first.as_deref(), r.second.as_deref(), r.third.as_deref()) {
            (Some("steps"), Some(id), Some("status")) => Ok(id),
            _ => Err(
                "reads `run` in a form the compiler cannot resolve; `run` holds only each \
                      Step's status, read as `run.steps.<id>.status` or \
                      `run.steps[\"<id>\"].status`"
                    .to_string(),
            ),
        },
    )
}

/// Where a value a template reads comes from, as the command boundary sees
/// it (ADR-0076, 2026-10-30). Ordered: an expression is as far outside as
/// the furthest of its reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Source {
    /// The Pipeline's own: a literal, `matrix`, a literal `with:` or a
    /// default.
    Pipeline,
    /// From outside, of a fixed type: an input declared `choice`, `boolean`
    /// or `number`, or an `event` field of a fixed shape
    /// ([`crate::event::FIXED`]: the commit SHA, a number, `fork`, the
    /// trigger kind). Its text may reach a command once checked at launch.
    Fixed,
    /// Any other value from outside: free text, a Step's results, any other
    /// event field. It reaches a Step only as an environment variable's
    /// value.
    Free,
}

/// The shape a fixed value from outside must have when the expression is
/// one read and nothing else (`inputs.region`, `event.sha`), checked when it
/// renders. Any other expression over fixed values is checked as a boolean
/// or a non-negative decimal number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape<'a> {
    /// A `choice` input: one of the values the Pipeline listed.
    Choice(&'a [String]),
    /// `event.sha`: `^[0-9a-f]{40}([0-9a-f]{24})?$`.
    Sha,
    /// `event.number`, `event.issue`: `^[0-9]+$`.
    Whole,
    /// `event.fork`: `true` or `false`.
    Bool,
    /// `event.kind`: one of [`crate::event::TRIGGER_KINDS`].
    Kind,
    /// A file input (ADR 0096 §1): its declared `path:`, which the compiler
    /// held to letters, digits, `.`, `_`, `+` and `-` in each segment.
    FilePath(&'a str),
}

impl Source {
    /// The two-way view the script check uses.
    pub(crate) fn value_source(self) -> ValueSource {
        match self {
            Source::Pipeline => ValueSource::Pipeline,
            Source::Fixed | Source::Free => ValueSource::Outside,
        }
    }
}

/// One input of a scope: where its value comes from and, for a `choice`
/// from outside, the values the Pipeline listed; for a file input, its
/// declared path.
#[derive(Debug, Clone)]
struct Input {
    source: Source,
    options: Option<Vec<String>>,
    path: Option<String>,
}

impl Input {
    /// An input from outside, by its declared type.
    fn outside(param: &ParamSpec) -> Self {
        match param.r#type {
            // No expression reads a secret input.
            _ if param.secret => Input {
                source: Source::Fixed,
                options: None,
                path: None,
            },
            ParamType::Choice => Input {
                source: Source::Fixed,
                options: Some(param.options.clone().unwrap_or_default()),
                path: None,
            },
            // A file input's value is the path the author declared, not
            // text from outside (never the uploaded file's name).
            ParamType::File => Input {
                source: Source::Fixed,
                options: None,
                path: param.path.clone(),
            },
            ParamType::Boolean | ParamType::Number => Input {
                source: Source::Fixed,
                options: None,
                path: None,
            },
            ParamType::String => Input {
                source: Source::Free,
                options: None,
                path: None,
            },
        }
    }
}

/// Where each value a scope's templates read through `inputs` comes from
/// ([`Source`]), for the checks that treat an outside value differently
/// from the Pipeline's own: the command boundary at launch and at compile,
/// and the script check.
#[derive(Debug, Clone)]
pub(crate) struct InputSources {
    inputs: BTreeMap<String, Input>,
    /// The source of `inputs` read whole (`size(inputs)`).
    whole: Source,
}

impl InputSources {
    /// The sources of `scope`'s inputs (`None`: a Step written in the
    /// Pipeline file). `declared` is the Run's declared inputs
    /// (`interface.inputs`), whose types decide which launch parameters are
    /// of a fixed type. Built from the outermost caller in, once per scope,
    /// so the work is the size of the chain's bindings, however the templates
    /// read each other.
    pub(crate) fn of(scope: Option<&Scope>, declared: &[ParamSpec]) -> Self {
        let run = || InputSources {
            inputs: declared
                .iter()
                .map(|p| (p.name.clone(), Input::outside(p)))
                .collect(),
            whole: Source::Free,
        };
        let Some(scope) = scope else {
            return run();
        };
        let chain: Vec<&Scope> = scope.chain().collect();
        let mut caller: Option<InputSources> = None;
        for s in chain.into_iter().rev() {
            let here = match &s.inputs {
                ScopeInputs::Run => run(),
                ScopeInputs::Bound(bindings) => {
                    let inputs: BTreeMap<String, Input> = bindings
                        .iter()
                        .map(|(name, b)| {
                            let read = match &b.value {
                                BoundValue::Literal(_) => Source::Pipeline,
                                // The library's declared path, held to the
                                // path rule: fixed, as a Pipeline file
                                // input's value is.
                                BoundValue::File(p) => {
                                    let input = Input {
                                        source: Source::Fixed,
                                        options: None,
                                        path: Some(p.path.clone()),
                                    };
                                    return (name.clone(), input);
                                }
                                // No expression reads it.
                                BoundValue::Secret(_) => Source::Fixed,
                                // A template with no caller scope fails at
                                // launch; until then it is from outside.
                                BoundValue::Template(t) => match &caller {
                                    Some(c) => c.of_template(t),
                                    None => Source::Free,
                                },
                            };
                            let input = match (read, b.param.as_deref()) {
                                (Source::Pipeline, _) => Input {
                                    source: Source::Pipeline,
                                    options: None,
                                    path: None,
                                },
                                // Converted to its declared type and checked
                                // when it renders.
                                (_, Some(param)) => Input::outside(param),
                                (_, None) => Input {
                                    source: Source::Free,
                                    options: None,
                                    path: None,
                                },
                            };
                            (name.clone(), input)
                        })
                        .collect();
                    let whole = inputs
                        .values()
                        .map(|i| i.source)
                        .max()
                        .unwrap_or(Source::Pipeline);
                    InputSources { inputs, whole }
                }
            };
            caller = Some(here);
        }
        caller.unwrap_or_else(run)
    }

    /// Where the input `name` comes from: from outside, as free text, when
    /// the scope does not have it.
    pub(crate) fn input(&self, name: &str) -> Source {
        self.inputs.get(name).map_or(Source::Free, |i| i.source)
    }

    /// Where the value of the expression `expr` comes from: as far outside
    /// as its furthest read. `matrix` is the Pipeline's own; an `event`
    /// field of a fixed shape is fixed; `outputs` (a Step's results), any
    /// other `event` read and any name not known here are free text from
    /// outside, and so is an expression that does not parse.
    pub(crate) fn of_expr(&self, expr: &str) -> Source {
        let Ok(reads) = cel::reads(expr) else {
            return Source::Free;
        };
        reads
            .iter()
            .map(|r| match r.var.as_str() {
                "matrix" => Source::Pipeline,
                "inputs" => match &r.first {
                    Some(name) => self.input(name),
                    None => self.whole,
                },
                // `event.sha`, not `event.sha.x`, `event[k]` or `event`.
                "event" => match (&r.first, &r.second) {
                    (Some(field), None) if crate::event::FIXED.contains(&field.as_str()) => {
                        Source::Fixed
                    }
                    _ => Source::Free,
                },
                _ => Source::Free,
            })
            .max()
            .unwrap_or(Source::Pipeline)
    }

    /// Where the text a template renders to comes from: as far outside as
    /// its furthest `${{ … }}`. An unterminated `${{` is free text from
    /// outside.
    pub(crate) fn of_template(&self, template: &str) -> Source {
        let (found, unterminated) = cel::scan_interpolations(template);
        if unterminated.is_some() {
            return Source::Free;
        }
        found
            .iter()
            .map(|i| self.of_expr(template[i.inner.clone()].trim()))
            .max()
            .unwrap_or(Source::Pipeline)
    }

    /// The shape of the fixed value `expr` reads, when `expr` is that read
    /// and nothing else: a `choice` input from outside (`inputs.region`),
    /// with the values the Pipeline listed, or an `event` field of a fixed
    /// shape (`event.sha`).
    pub(crate) fn shape(&self, expr: &str) -> Option<Shape<'_>> {
        match cel::path(expr)?.as_slice() {
            [var, name] if var == "inputs" => {
                let input = self.inputs.get(name)?;
                if let Some(path) = &input.path {
                    return Some(Shape::FilePath(path));
                }
                input.options.as_deref().map(Shape::Choice)
            }
            [var, field] if var == "event" => match field.as_str() {
                "sha" => Some(Shape::Sha),
                "number" | "issue" => Some(Shape::Whole),
                "fork" => Some(Shape::Bool),
                "kind" => Some(Shape::Kind),
                _ => None,
            },
            _ => None,
        }
    }
}
