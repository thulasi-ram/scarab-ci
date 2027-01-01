//! The pipeline IR (ADR-0009): the validated, versioned form a Pipeline file
//! compiles to ([`PipelineIr`]), its triggers and concurrency, and the rules
//! about its values that the compiler and the launch path share (library
//! names, a library's `requires:`, step ids in URLs, the env names Scarab
//! sets).

use crate::cel::shown;
use crate::params::Interface;
use crate::scope::{file_placements, FilePlacement};
use crate::step::{
    is_false, Gate, LibraryPermissions, OriginEntry, OriginKind, Resources, SharedServiceSpec,
    StepSpec,
};
use serde::{Deserialize, Serialize};

/// Current schema version emitted by the compiler. Runs are self-describing
/// (ADR-0022): the IR carries this so an engine can reason about older Runs.
///
/// Bumped to `2` for ADR-0043: `interface.inputs` grew from a list of bare
/// parameter names into a list of typed [`ParamSpec`]s. Old IRs (`ir_version:
/// 1`, bare-string inputs) still load — the custom [`ParamSpec`] deserialize
/// accepts a bare string as `{ name, type: string, required: true }`.
pub const IR_VERSION: u32 = 2;

/// The IR version of a Pipeline with a Step that has a [`Scope`] (ADR-0076):
/// a Step inlined from a library, whose `inputs` are its own bindings and not
/// the Run's launch parameters. Recorded on the Run (`runs.ir_version`).
pub const IR_VERSION_SCOPED: u32 = 3;

/// The IR version of a Pipeline whose Steps need a renderer that has
/// [`OutputSource::Instances`] (a library Step reading every instance of a
/// matrix Step of its library as a list) or the CEL `join` function. A
/// server that predates it would refuse the scope, or fail the template, at
/// launch; it refuses the Run's Steps by their version instead.
pub const IR_VERSION_INSTANCES: u32 = 4;

/// The IR version of a Pipeline with a Step that has a `skip_when`
/// (ADR-0094 §9): a server that predates it could not decide the skip, so
/// it refuses the Run's Steps by their version. A Pipeline that does not use
/// it keeps its version.
pub const IR_VERSION_SKIP_WHEN: u32 = 5;

/// The IR version of a Pipeline with a gate whose `approve_when` reads
/// `outputs` (ADR-0095 §7): it approves only when every Step whose Results
/// it reads succeeded. A server that predates the rule could approve from
/// an allowed failure's missing Results, so it refuses the Run's Steps by
/// their version and its gates wait for a person.
pub const IR_VERSION_APPROVE_WHEN_OUTPUTS: u32 = 6;

/// The IR version of a Pipeline where a Step written in the Pipeline file
/// reads a matrix Step as the list of its legs, through `outputs` or
/// `run.steps`, or a library Step reads one through `run.steps` (ADR-0095
/// §1). A scope then lists them ([`OutputSource::Instances`] in a scope
/// whose `inputs` are the Run's, [`Scope::run_lists`]). A server that
/// predates it would read no value there, so it refuses the Run's Steps by
/// their version and its gates wait for a person. A Run stored with an
/// older version keeps the reading it was compiled with: its Pipeline-file
/// Steps have no list in their scope, and a `skip_when` of version 5 or 6
/// reads the list from the `skip_scope` stored beside it.
///
/// [`OutputSource::Instances`]: crate::OutputSource::Instances
/// [`Scope::run_lists`]: crate::Scope::run_lists
pub const IR_VERSION_MATRIX_LISTS: u32 = 7;

/// The IR version from which the interface may declare a `type: file` input
/// (ADR-0096), with its `path:` and `max_size:`. A server that predates it
/// cannot decode the input, and would not place the file before a Step runs,
/// so it refuses the Run's Steps by their version. A Pipeline with no file
/// input keeps the version it had.
pub const IR_VERSION_FILE_PARAMS: u32 = 8;

/// The IR version of a Pipeline with a plugin gate that names a connection
/// (ADR 0097 §2, §9): a server that predates it cannot read the gate's
/// `connections`, so it refuses the Run's Steps by their version and its
/// gates wait. A Pipeline whose plugin invokes name none keeps its version.
pub const IR_VERSION_PLUGIN_CONNECTIONS: u32 = 9;

/// The IR version of a Pipeline with a Step that carries `library_requests`
/// (ADR 0099 §5): a server that predates it cannot read them, and would not
/// check the org's choice again when the Step launches, so it refuses the
/// Run's Steps by their version. A Pipeline that invokes no library with a
/// `permissions:` list keeps its version.
pub const IR_VERSION_LIBRARY_PERMISSIONS: u32 = 10;

/// The IR version of a Pipeline with a Step that names a cloud identity target
/// (ADR 0105): a server that predates it would not read the target, and would
/// ask for the identity without one, so it refuses the Run's Steps by their
/// version. A Pipeline that names no target keeps its version.
pub const IR_VERSION_IDENTITY_TARGETS: u32 = 11;

/// The IR version of a Run with a Step that asks for a cloud identity usable
/// before approval (ADR 0107): a server that predates it would sign such an
/// identity's credential as an approved Step's, so it refuses the Run's Steps
/// by their version. Set when the Run is created, never by the compiler, which
/// does not know which identities the org marked.
pub const IR_VERSION_BEFORE_APPROVAL: u32 = 12;

/// The IR version of a Pipeline with `format:` on any input it holds (ADR
/// 0108), and of one compiled by Scarab 0.35 with a `type: secret` input: a
/// server that predates it cannot decode the input and would launch a Step
/// without its secret, so it refuses the Run's Steps by their version. Any
/// other Pipeline keeps its version.
pub const IR_VERSION_SECRET_INPUTS: u32 = 13;

/// The IR version of a Pipeline with a `secret: true` input (ADR 0109): a
/// server that predates it cannot decode the input, nor the binding of a
/// library's or a plugin gate's input to one, so it refuses the Run's Steps by
/// their version. A Pipeline with none keeps its version.
pub const IR_VERSION_SECRET_MODIFIER: u32 = 14;

/// The highest IR version this build understands. A Run stored with a higher
/// one was compiled by a newer server, whose Steps may render in a way this
/// one does not know: the engine refuses to launch them
/// (`scarab_engine::render::render_launch_spec`), and the compiler refuses a
/// Pipeline that declares one.
pub const IR_VERSION_MAX: u32 = IR_VERSION_SECRET_MODIFIER;

fn default_ir_version() -> u32 {
    IR_VERSION
}

/// The compiled, versioned intermediate representation of a pipeline.
///
/// Post-compile invariant: every [`StepSpec::matrix`] is `None` (all matrices
/// have been expanded) and step ids are unique.
// Note: no `Eq` — a [`ParamSpec::default`] may hold an arbitrary
// `serde_json::Value` (which is `PartialEq` but not `Eq`), so the whole IR is
// only `PartialEq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineIr {
    /// Schema version of the IR, for forward/backward compatibility.
    #[serde(default = "default_ir_version")]
    pub ir_version: u32,
    /// `kind: library` marks a file as a library (ADR-0076 §2): it is only
    /// ever inlined by an `invoke:`, has no `on:` triggers, and cannot run as
    /// a Pipeline. Absent means a Pipeline. A compiled IR never carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<PipelineKind>,
    /// `requires:` in a library: the Scarab versions it works with, read
    /// before the rest of the file and checked against this build's version.
    /// Only a library sets it; a compiled IR never carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<Requires>,
    /// `permissions:` in a library: what its Steps ask the org for (ADR
    /// 0099). Only a library sets it; a compiled IR never carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<LibraryPermissions>,
    /// Optional human display name (`name:`) — what the UI shows for the run's
    /// pipeline. Absent means the caller falls back to the `.scarab/<file>` bare
    /// name (so `ci.yaml` reads as `ci`). Overriding it lets a workflow present a
    /// friendlier label without renaming the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The heading the Run pipeline page lists this pipeline under
    /// (`display_category:`). Display only: it changes nothing about a Run,
    /// so a compiled IR never carries it. Checked by
    /// [`checked_display_category`]; a library that sets it is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_category: Option<String>,
    /// The events that start this pipeline (`on:`), keyed by trigger kind. Empty
    /// means "no automatic triggers" (API/manual only). Matched against a
    /// normalized forge event via [`matches_trigger`] (ADR-0009, 0010).
    #[serde(default, rename = "on", skip_serializing_if = "Triggers::is_empty")]
    pub triggers: Triggers,
    /// Optional concurrency group: serializes this run against others in the same
    /// group under a [`Concurrency::policy`] (ADR-0011, 0032). Absent means the
    /// run is unconstrained. The engine wiring is `Db::set_run_concurrency`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<Concurrency>,
    /// The Environment that governs this pipeline's runs, if any (ADR-0024,
    /// 0032, 0074 §2): its runs are checked against the Environment's protection
    /// rules at admission, get its scoped secrets, and opt out of newest-wins
    /// auto-cancel. Naming an Environment does not mark a run as a deploy; see
    /// [`PipelineIr::deploy`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// `deploy: true` marks this pipeline's runs as **deploy Runs** (ADR-0074
    /// §2) — what the Runs list's deploy filter selects. Independent of
    /// `environment:`: an Environment-governed run may be a smoke test or a
    /// backup, and only the author knows which runs deploy. A Step can carry
    /// the mark instead ([`StepSpec::deploy`]); see [`PipelineIr::is_deploy`].
    /// Besides the filter, it changes one thing: a deploy run opts out of
    /// newest-wins auto-cancel, as an Environment-governed run does, so a newer
    /// push never cancels a deploy half-way. No admission or secrets.
    #[serde(default, skip_serializing_if = "is_false")]
    pub deploy: bool,
    /// The operator [`RetentionProfile`] this pipeline's runs age under
    /// (ADR-0065 s2) — a NAME only, resolved against the operator registry at
    /// sweep time (so an operator retune applies retroactively, which is the
    /// point). Absent = the registry's `default` profile, else the flat env
    /// TTLs. Rides into `runs.ir` untouched; the author never defines values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_profile: Option<String>,
    /// The reuse **interface** of a Library pipeline (ADR-0038): the parameter
    /// names it requires and the output names it exposes to an `invoke:` caller.
    /// Only meaningful when this pipeline is invoked (it is authoring metadata for
    /// a `.scarab/lib/**` module); irrelevant on a top-level triggered pipeline.
    /// Distinct from the per-step workspace `inputs:`/`outputs:` (ADR-0007, 0035).
    #[serde(default, skip_serializing_if = "Interface::is_empty")]
    pub interface: Interface,
    /// Opt-in run budget in seconds: the run fails once its
    /// **active** time (gate-suspended time excluded) exceeds this. No default
    /// — a run suspended for weeks on a gate is the core feature, not a hang; forward
    /// progress rests on step timeouts and gate expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<u32>,
    /// Pipeline-level **shared services** (ADR-0058): Run-scoped standalone
    /// service instances a Step opts into with [`uses:`](StepSpec::uses). Unlike
    /// a per-Step [sidecar](StepSpec::services), a shared service is a standalone
    /// Pod with a cluster DNS name (`<name>:<port>`), born eagerly at Run start
    /// and torn down at the Run/Take terminal (namespace-per-run teardown, not a
    /// refcount) — a fresh instance per Take. It is **not** a `needs`-able DAG
    /// node and is explicitly *unfenced* external state (the double-effect
    /// contract is the author's, ADR-0021). Empty = no shared services.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<SharedServiceSpec>,
    pub steps: Vec<StepSpec>,
}

/// The most characters a `display_category:` holds: one line of the Run
/// pipeline page's list.
pub const MAX_DISPLAY_CATEGORY_CHARS: usize = 40;

/// `written` as the category to show: without the spaces around it, or why
/// it cannot be one.
pub fn checked_display_category(written: &str) -> Result<&str, String> {
    let category = written.trim();
    if category.is_empty() {
        return Err("`display_category` is empty; write a name or remove it".to_string());
    }
    if category.chars().count() > MAX_DISPLAY_CATEGORY_CHARS {
        return Err(format!(
            "`display_category` is longer than {MAX_DISPLAY_CATEGORY_CHARS} characters"
        ));
    }
    if category.chars().any(crate::params::is_hidden_char) {
        return Err(
            "`display_category` has a control character or a character that cannot be seen; \
             remove it"
                .to_string(),
        );
    }
    Ok(category)
}

impl PipelineIr {
    /// Is a Run of this pipeline a **deploy Run** (ADR-0074 §2)? Yes when the
    /// pipeline is marked `deploy: true` or any of its Steps is. Static: read
    /// from the IR when the Run is created.
    pub fn is_deploy(&self) -> bool {
        self.deploy || self.steps.iter().any(|s| s.deploy)
    }

    /// The ids of the Steps marked `deploy: true`, in IR order — empty when
    /// only the pipeline is marked.
    pub fn deploy_steps(&self) -> Vec<String> {
        self.steps
            .iter()
            .filter(|s| s.deploy)
            .map(|s| s.id.clone())
            .collect()
    }

    /// Every place one of the Run's file inputs lands (ADR 0096 §4): each
    /// file input at the path the interface declares, then each placement a
    /// library Step's `with:` binds, once per input and path, ordered by
    /// path, then input. A Run stores the file once for each. When two
    /// library inputs place the same file at the same path, the smaller
    /// `max_size` is kept.
    pub fn file_placements(&self) -> Vec<FilePlacement> {
        let declared = &self.interface.inputs;
        let mut all = file_placements(None, declared);
        for step in self.steps.iter().filter(|s| !s.is_gate()) {
            all.extend(file_placements(step.scope.as_ref(), declared));
        }
        let mut kept: std::collections::BTreeMap<(String, String), Option<u64>> =
            std::collections::BTreeMap::new();
        for p in all {
            let key = (p.path().to_string(), p.input().to_string());
            let limit = kept.entry(key).or_insert(p.max_size());
            *limit = match (*limit, p.max_size()) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
        kept.into_iter()
            .map(|((path, input), max_size)| FilePlacement::new(input, path, max_size))
            .collect()
    }
}

/// The `kind:` of an authored file (ADR-0076 §2). `library` is the only value;
/// a file without `kind:` is a Pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineKind {
    /// A file only an `invoke:` can use.
    Library,
}

/// A pipeline's `concurrency:` block (ADR-0011, 0032). The `group` is a (possibly
/// `${{ … }}`-interpolated) key; runs sharing a resolved group contend for its
/// single slot, admitted per `policy`. Kept as strings so this pure crate stays
/// independent of the engine's `ConcurrencyPolicy` — the server maps `policy` via
/// `ConcurrencyPolicy::from_wire` at the wiring boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Concurrency {
    pub group: String,
    /// `queue` (wait for the slot, the safe default), `cancel-in-progress`
    /// (cancel the current holder) or `replace-waiting` (cancel every older
    /// Run of the group that has not reached its commit point, ADR-0092).
    /// Validated at submit time.
    #[serde(default = "default_policy")]
    pub policy: String,
}

fn default_policy() -> String {
    "queue".to_string()
}

/// The concurrency policies the engine understands (mirrors the wire tokens of
/// `scarab_engine::ConcurrencyPolicy`; duplicated here to keep the crate pure).
pub(crate) const CONCURRENCY_POLICIES: [&str; 3] =
    ["queue", "cancel-in-progress", "replace-waiting"];

/// The gate kinds a `gate:` step may declare (ADR-0008, 0032): `manual`
/// (approval), `timer` (wait a duration), `external` (release via API/webhook),
/// and gates can fail with a reason (ADR-0070 §9). `deployment` was a fourth
/// kind until ADR-0074 removed the Deployment record; the check refuses it
/// with [`RETIRED_DEPLOYMENTS`].
///
/// `plugin` (ADR-0076 §7) is released by a plugin installation and comes only
/// from `invoke: plugin:<installation>/<gate>`.
pub(crate) const GATE_KINDS: [&str; 4] = ["manual", "timer", "external", "plugin"];

/// The Pipeline check's answer to a `clone:` Step, removed by ADR-0076 §9:
/// it names the library that replaces it.
pub const RETIRED_CLONE: &str = "the `clone` Step kind was removed (ADR-0076 §9); check out \
    the repository with `invoke: lib:scarab-ci::source::clone`, and set `depth`, `submodules` and \
    `lfs` under `with:`";

/// The docs section an org admin follows to install the build library.
pub const BUILD_LIBRARY_DOCS: &str =
    "https://thulasi-ram.github.io/scarab-ci/usage/libraries/#install-scarabs-build-library";

/// What a `build:` Step, a kind the ADR-0018 amendment of 2026-11-12
/// removed, was written with: the fields [`retired_build`] carries into the
/// replacement it suggests. The Pipeline check fills it from the authored
/// Step; a launch of a stored Step fills it from what was stored.
#[derive(Debug, Clone, Default)]
pub struct RetiredBuild<'a> {
    /// The Step's id as written (a matrix coordinate removed).
    pub id: &'a str,
    /// The `build:` mapping, as written or stored (`image`, `context`,
    /// `dockerfile`, `push`); other keys are left out.
    pub build: Option<&'a serde_json::Value>,
    pub needs: &'a [String],
    pub when: Option<&'a str>,
    pub timeout: Option<u32>,
    pub resources: Option<&'a Resources>,
    pub placement_profiles: &'a [String],
}

/// The answer to a `build:` Step, at the Pipeline check and when a Step
/// stored as one would launch: the replacement invoke, written from the
/// Step's own fields (a `${{ … }}` in them kept as written), and what an org
/// admin does first. The same text in both places. The replacement is
/// indented four spaces, so a reader that splits a compile error's list
/// (`\n  - `, see [`diagnostic::diagnostics`]) keeps it in one diagnostic.
pub fn retired_build(step: &RetiredBuild<'_>) -> String {
    use std::fmt::Write as _;
    // A value as YAML: a plain word stays plain, anything else is a JSON
    // string, which YAML reads as a double-quoted scalar.
    fn scalar(v: &str) -> String {
        let plain = !v.is_empty()
            && v.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c))
            && !matches!(v, "true" | "false" | "null" | "yes" | "no" | "on" | "off")
            && v.parse::<f64>().is_err();
        if plain {
            v.to_string()
        } else {
            serde_json::to_string(v).unwrap_or_default()
        }
    }
    fn list(items: &[String]) -> String {
        let items: Vec<String> = items.iter().map(|i| scalar(i)).collect();
        format!("[{}]", items.join(", "))
    }
    let mut with = Vec::new();
    let field = |key: &str| step.build.and_then(|b| b.get(key));
    match field("image") {
        Some(serde_json::Value::String(v)) if !v.is_empty() => {
            with.push(format!("image: {}", scalar(v)))
        }
        _ => with.push("image: <the image to build>".to_string()),
    }
    for key in ["context", "dockerfile"] {
        if let Some(serde_json::Value::String(v)) = field(key) {
            if !v.is_empty() {
                with.push(format!("{key}: {}", scalar(v)));
            }
        }
    }
    match field("push") {
        Some(serde_json::Value::Bool(true)) => with.push("push: true".to_string()),
        Some(serde_json::Value::String(v)) if !v.is_empty() && v != "false" => {
            with.push(format!("push: {}", scalar(v)))
        }
        _ => {}
    }
    let mut out = format!(
        "step `{}`: the `build` step kind was removed; replace the step with:\n    - id: {}\n",
        step.id,
        scalar(step.id)
    );
    if !step.needs.is_empty() {
        let _ = writeln!(out, "      needs: {}", list(step.needs));
    }
    if let Some(when) = step.when {
        let _ = writeln!(
            out,
            "      when: {}",
            serde_json::to_string(when).unwrap_or_default()
        );
    }
    if let Some(timeout) = step.timeout {
        let _ = writeln!(out, "      timeout: {timeout}");
    }
    if let Some(r) = step.resources {
        let fields: Vec<String> = [
            ("cpu_millis", r.cpu_millis),
            ("cpu_limit_millis", r.cpu_limit_millis),
            ("memory_mib", r.memory_mib),
            ("memory_limit_mib", r.memory_limit_mib),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| format!("{k}: {v}")))
        .collect();
        if !fields.is_empty() {
            let _ = writeln!(out, "      resources: {{ {} }}", fields.join(", "));
        }
    }
    if !step.placement_profiles.is_empty() {
        let _ = writeln!(
            out,
            "      placement_profiles: {}",
            list(step.placement_profiles)
        );
    }
    let _ = writeln!(out, "      invoke: lib:scarab-ci::image::build");
    let _ = writeln!(out, "      with: {{ {} }}", with.join(", "));
    let _ = write!(
        out,
        "The old step's `env`, `retry` and `artifacts` are not carried over: an invoke step \
         does not take them. The library cannot pull a private base image yet.\n\
         An org admin must first install lib:scarab-ci::image::build and trust it for the build \
         sandbox, and with the registry credential to push: see {BUILD_LIBRARY_DOCS}"
    );
    out
}

/// How a Step of a stored IR, as JSON, holds its gate, whichever version
/// stored it (ADR-0091 §1 moved its settings under `gate:`); `None` for a
/// Step that is not a gate. For a reader that does not decode the whole
/// [`StepSpec`].
pub fn stored_gate(step: &serde_json::Value) -> Option<Gate> {
    StoredGateKeys::deserialize(step).ok()?.gate()
}

/// The keys a Step of a stored IR holds its gate in: `gate`, and the
/// settings flat beside it (see `StepSpec`'s `Serialize`). For a reader
/// that decodes a Step into a type of its own: `#[serde(flatten)]` it
/// there, and ask [`gate`](Self::gate).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct StoredGateKeys {
    #[serde(default)]
    gate: Option<Gate>,
    #[serde(default)]
    gate_after: Option<serde_json::Value>,
    #[serde(default)]
    gate_expires_after: Option<serde_json::Value>,
    #[serde(default)]
    approve_when: Option<serde_json::Value>,
}

impl StoredGateKeys {
    /// The Step's gate with its settings, wherever they were stored; `None`
    /// for a Step that is not a gate.
    pub fn gate(&self) -> Option<Gate> {
        let mut gate = self.gate.clone()?;
        read_flat_gate_keys(
            &mut gate,
            self.gate_after.as_ref(),
            self.gate_expires_after.as_ref(),
            self.approve_when.as_ref(),
        );
        Some(gate)
    }
}

/// Fill a setting `gate` leaves unset from the flat key a stored IR holds
/// it in; a value of the wrong type is left out.
fn read_flat_gate_keys(
    gate: &mut Gate,
    after: Option<&serde_json::Value>,
    expires_after: Option<&serde_json::Value>,
    approve_when: Option<&serde_json::Value>,
) {
    let secs = |v: Option<&serde_json::Value>| -> Option<u32> { v?.as_u64()?.try_into().ok() };
    gate.after = gate.after.or(secs(after));
    gate.expires_after = gate.expires_after.or(secs(expires_after));
    gate.approve_when = gate
        .approve_when
        .take()
        .or_else(|| approve_when?.as_str().map(str::to_string));
}

/// [`StepSpec`]'s serde is derived with `remote = "Self"`, so these impls
/// can add to it what a stored IR needs.
impl Serialize for StepSpec {
    /// The shape a server from before ADR-0091 (0.18) reads, during a
    /// rolling update or after a rollback: `gate` as its kind alone, and its
    /// settings as the flat keys beside it (`gate_after`,
    /// `gate_expires_after`). A Run with no `approve_when` stores what 0.18
    /// stored. `approve_when` is a flat key too, which such a server refuses
    /// as unknown; the CHANGELOG says to finish the upgrade before a
    /// pipeline uses it. A gate with no kind yet (an `invoke: plugin:` Step
    /// before it compiles) keeps its map.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(gate) = self
            .gate
            .as_ref()
            .filter(|g| g.kind().is_some_and(|kind| **g != Gate::of_kind(kind)))
        else {
            return StepSpec::serialize(self, serializer);
        };
        let mut flat = self.clone();
        flat.gate = gate.kind().map(Gate::of_kind);
        flat.moved_gate_after = gate.after.map(Into::into).or(flat.moved_gate_after);
        flat.moved_gate_expires_after = gate
            .expires_after
            .map(Into::into)
            .or(flat.moved_gate_expires_after);
        flat.flat_approve_when = gate
            .approve_when
            .clone()
            .map(Into::into)
            .or(flat.flat_approve_when);
        StepSpec::serialize(&flat, serializer)
    }
}

impl<'de> Deserialize<'de> for StepSpec {
    /// The derived decoding, then the flat gate keys (of a stored IR, or a
    /// Pipeline file from before ADR-0091) copied under `gate:`, where every
    /// reader looks; a setting the `gate:` map sets wins. They stay set, for
    /// the Pipeline check to refuse in a Pipeline file.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut step = StepSpec::deserialize(deserializer)?;
        if let Some(gate) = &mut step.gate {
            read_flat_gate_keys(
                gate,
                step.moved_gate_after.as_ref(),
                step.moved_gate_expires_after.as_ref(),
                step.flat_approve_when.as_ref(),
            );
        }
        Ok(step)
    }
}

/// The Pipeline check's answer to a Step written with `gate_after` or
/// `gate_expires_after`, which ADR-0091 §1 moved under `gate:`: the `gate:`
/// line to write instead, built from what the Step was written with. `who`
/// names the Step in the message (``step `id` in library `l` ``); `gate`
/// is its `gate:` (if any), `invoke` whether it is an `invoke:` Step
/// (a plugin gate, whose kind its plugin sets). The line is indented four
/// spaces, so a reader that splits a compile error's list (`\n  - `, see
/// [`diagnostic::diagnostics`](crate::diagnostic::diagnostics)) keeps it in
/// one diagnostic.
pub(crate) fn moved_gate_keys(
    who: &str,
    gate: Option<&Gate>,
    invoke: bool,
    after: Option<&serde_json::Value>,
    expires_after: Option<&serde_json::Value>,
) -> Option<String> {
    let written: Vec<&str> = [("gate_after", after), ("gate_expires_after", expires_after)]
        .into_iter()
        .filter_map(|(key, v)| v.map(|_| key))
        .collect();
    if written.is_empty() {
        return None;
    }
    let kind = match gate.and_then(Gate::kind) {
        Some(kind) => Some(kind.to_string()),
        None if invoke => None,
        None if after.is_some() => Some("timer".to_string()),
        None => Some("manual".to_string()),
    };
    // A value as written: a number stays a number, anything else is a JSON
    // string, which YAML reads as a double-quoted scalar.
    let scalar = |v: &serde_json::Value| match v {
        serde_json::Value::String(s) => serde_json::to_string(s).unwrap_or_default(),
        other => other.to_string(),
    };
    let setting = |set: Option<u32>, written: Option<&serde_json::Value>| {
        set.map(|n| n.to_string()).or(written.map(scalar))
    };
    let fields: Vec<String> = [
        ("kind", kind),
        ("after", setting(gate.and_then(|g| g.after), after)),
        (
            "expires_after",
            setting(gate.and_then(|g| g.expires_after), expires_after),
        ),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.map(|v| format!("{k}: {v}")))
    .collect();
    let keys = written
        .iter()
        .map(|k| format!("`{k}`"))
        .collect::<Vec<_>>()
        .join(" and ");
    let verb = if written.len() == 1 { "was" } else { "were" };
    Some(format!(
        "{who}: {keys} {verb} removed; a gate's settings are written under `gate:`. \
         Write:\n    gate: {{ {} }}",
        fields.join(", ")
    ))
}

/// The Pipeline check's answer to `deployment_requests` and `gate: deployment`,
/// both removed by ADR-0074: it names what replaces them.
pub const RETIRED_DEPLOYMENTS: &str = "deployments are no longer recorded by Scarab \
    (ADR-0074); mark the step `deploy: true` and wait for your CD tool in a step (for \
    example `argocd app wait`)";

/// The env Scarab sets on a sandboxed or `registry_auth` Step at each launch
/// (ADR-0018, amendment of 2026-11-12): `true` for a fork pull request, or a
/// Run locked out of its Environment's secrets, else `false`, read from the
/// Run's stored lock and its recorded trigger. The build library's build
/// Step stops exporting its cache, and its push Step stops pushing, when it
/// is `true`. No Step may set it.
pub const FORK_PR_ENV: &str = "SCARAB_FORK_PR";

/// The env the Kubernetes executor sets on a `rootless-buildkit` sandboxed
/// Step at each launch (git-bug dfa1b5f): `true` when the Step's Pod runs in
/// its own user namespace (`hostUsers: false`) with an unmasked `/proc`, so
/// BuildKit can run with its process sandbox (the default); `false` when the
/// operator turned it off (`SCARAB_BUILDKIT_PROCESS_SANDBOX=off` on the
/// server). The server's own setting shares the name. The build library drops
/// `--oci-worker-no-process-sandbox` only when it is `true` and the
/// container's uid map shows a user namespace of its own, and stops when it
/// is `true` and the uid map is the initial user namespace's or cannot be
/// read. No Step may set it.
pub const BUILDKIT_PROCESS_SANDBOX_ENV: &str = "SCARAB_BUILDKIT_PROCESS_SANDBOX";

/// The result a build library writes when BuildKit ran with its process
/// sandbox and the build succeeded (git-bug dfa1b5f):
/// `/scarab/results/process_sandbox.json`, `{"confirmed": true}`. Scarab's
/// build library (github.com/scarab-ci/image) writes it from the commit that
/// fails rather than builds without the sandbox. After a `rootless-buildkit`
/// Step that succeeded without it, in a Pod made for the sandbox, the Step's
/// page says its build library did not confirm the sandbox.
pub const PROCESS_SANDBOX_RESULT: &str = "process_sandbox";

/// `id` as one URL path segment: every byte but RFC 3986's unreserved
/// characters (`A-Z a-z 0-9 - . _ ~`) is percent-encoded. A Step id can hold
/// `/` (an invoked library's Steps are `{invoke id}/{id}`) and a matrix
/// Step's id holds `[`, `]`, `,` and `=` (`base[k=v,…]`), so a URL that
/// carries one raw gains path segments and matches no route. Every URL that
/// carries a Step id, a service name or another id puts it through this; the
/// server's `Path` extractor decodes it back.
pub fn url_path_segment(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for b in id.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod url_path_segment_tests {
    use super::url_path_segment;

    #[test]
    fn a_step_id_is_one_path_segment() {
        assert_eq!(url_path_segment("build"), "build");
        assert_eq!(url_path_segment("amd64/image"), "amd64%2Fimage");
        assert_eq!(
            url_path_segment("test[os=linux,arch=arm64]"),
            "test%5Bos%3Dlinux%2Carch%3Darm64%5D"
        );
        assert_eq!(url_path_segment("a b%"), "a%20b%25");
        assert_eq!(url_path_segment("é"), "%C3%A9");
    }
}

/// The env names Scarab itself sets in a Step's Pod or process: the
/// executors' fence, results, artifacts, cache, secrets and workspace variables, and
/// one `SCARAB_PARAM_<NAME>` per input (ADR-0008). A Step's own `env:`
/// entry under one of these names would be overwritten or would overwrite
/// Scarab's, so a templated value may not use one on a `forge_token` Step.
/// `scarab-executor-k8s` checks that every `SCARAB_*` name it sets is here.
pub const SCARAB_SET_ENV: [&str; 11] = [
    FORK_PR_ENV,
    BUILDKIT_PROCESS_SANDBOX_ENV,
    "SCARAB_RUN",
    "SCARAB_STEP",
    "SCARAB_ATTEMPT",
    "SCARAB_RESULTS",
    "SCARAB_RESULTS_URL",
    "SCARAB_RESULTS_TOKEN",
    "SCARAB_ARTIFACTS",
    "SCARAB_CACHE_ROOTS",
    "SCARAB_SECRETS",
];

/// Prefixes of env names Scarab sets: `SCARAB_PARAM_<NAME>` per input, the
/// workspace fetcher's `SCARAB_WORKSPACE_*` and `SCARAB_SNAPSHOT_*`,
/// `SCARAB_IDENTITY_<NAME>_TOKEN_FILE` per cloud identity (ADR-0090), and
/// `SCARAB_LIBRARY_IDENTITY_<ENTRY>` per cloud identity a library Step got
/// (ADR 0099).
pub const SCARAB_SET_ENV_PREFIXES: [&str; 5] = [
    "SCARAB_PARAM_",
    "SCARAB_WORKSPACE_",
    "SCARAB_SNAPSHOT_",
    crate::step::CLOUD_IDENTITY_ENV_PREFIX,
    crate::step::LIBRARY_IDENTITY_ENV_PREFIX,
];

/// Whether Scarab sets the env name `name` itself ([`SCARAB_SET_ENV`],
/// [`SCARAB_SET_ENV_PREFIXES`]).
pub fn scarab_sets_env(name: &str) -> bool {
    SCARAB_SET_ENV.contains(&name) || SCARAB_SET_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Whether `name` is one a `forge_token` Step may give a templated value:
/// `SCARAB_` followed by upper-case letters, digits and `_`. No program
/// other than the Step's own reads a name in that space, so the value
/// stays data; `PATH`, `LD_PRELOAD`, `GIT_SSH_COMMAND` and the like make
/// their value code.
pub(crate) fn templated_env_name_ok(name: &str) -> bool {
    name.strip_prefix("SCARAB_").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    })
}

/// A pipeline's `on:` block: trigger kind (e.g. `push`, `pull_request`) → filter.
/// Kinds are the canonical vocabulary of `scarab_forge::TriggerKind`, kept as
/// strings so this pure crate need not depend on the forge domain.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Triggers(pub std::collections::BTreeMap<String, TriggerFilter>);

impl Triggers {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// A filter narrowing when a trigger kind fires: an optional CEL predicate over
/// the event context (`when:`). Absent `when` means the kind always matches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// `on: cron:` only: when the Pipeline fires, as [`cron`] expressions in
    /// UTC. Written as one string or a list; required on `cron` and refused on
    /// every other kind by [`validate`]. A cron Run builds the default
    /// branch's head (git-bug 5d5fc8a).
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "one_or_many"
    )]
    pub schedule: Vec<String>,
    /// `on: upstream:` only: the pipeline in this repository whose finished
    /// Runs start this one, by its name (its `name:`, else its file name
    /// without `.scarab/` and the extension). Required on `upstream` and
    /// refused on every other kind by [`validate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
    /// `on: upstream:` only: which endings of the upstream Run start this
    /// one, [`UPSTREAM_STATUSES`]. One string or a list; empty means
    /// `succeeded`.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "one_or_many"
    )]
    pub status: Vec<String>,
}

/// The upstream endings an `on: upstream:` may name in `status:`.
pub const UPSTREAM_STATUSES: [&str; 2] = ["succeeded", "failed"];

/// The longest chain of `on: upstream:` Runs: a Run whose chain of upstream
/// pipelines is this long starts no follow-up.
pub const MAX_UPSTREAM_CHAIN: usize = 8;

/// The pipeline an `on: upstream:` filter follows and the endings it takes
/// (`succeeded` when it names none).
pub fn upstream_follows(filter: &TriggerFilter) -> Option<(&str, Vec<&str>)> {
    let pipeline = filter.pipeline.as_deref()?.trim();
    if pipeline.is_empty() {
        return None;
    }
    let statuses = if filter.status.is_empty() {
        vec!["succeeded"]
    } else {
        filter.status.iter().map(|s| s.trim()).collect()
    };
    Some((pipeline, statuses))
}

/// A YAML value that is one string or a list of strings.
fn one_or_many<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}

/// The `on: cron:` schedules a Pipeline declares, as written. Empty when it
/// has no `cron` trigger.
pub fn cron_schedules(ir: &PipelineIr) -> &[String] {
    ir.triggers
        .0
        .get("cron")
        .map(|f| f.schedule.as_slice())
        .unwrap_or_default()
}

/// The longest library name, in bytes.
pub const LIBRARY_NAME_MAX: usize = 255;

/// The library name rule, as messages state it.
pub const LIBRARY_NAME_RULE: &str = "a library name is parts of letters, digits, `.`, `_` and \
    `-`, joined by `::` or `/`, each part starting with a letter, digit or `_`, at most 255 \
    bytes in all";

/// Why `name` is not a library name, or `None` when it is one. The one rule
/// for the name in `invoke: lib:<name>` and for the name an org installs a
/// library under: 1 to [`LIBRARY_NAME_MAX`] ASCII bytes, split into parts on
/// `::` and `/`, every part non-empty and matching
/// `[A-Za-z0-9_][A-Za-z0-9._-]*`. So no leading or trailing separator, no
/// empty part, no lone `:`, and no whitespace, quotes or other punctuation.
/// Case-sensitive; a name is stored as written.
pub fn library_name_error(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some(format!("the name is empty; {LIBRARY_NAME_RULE}"));
    }
    if name.len() > LIBRARY_NAME_MAX {
        return Some(format!(
            "the name is {} bytes, longer than {LIBRARY_NAME_MAX}",
            name.len()
        ));
    }
    if library_name_parts(name).all(library_name_part_ok) {
        None
    } else {
        Some(LIBRARY_NAME_RULE.to_string())
    }
}

/// The parts of a library name, split on `/` and `::`. A lone `:` stays in
/// its part, where [`library_name_error`] refuses it.
fn library_name_parts(name: &str) -> impl Iterator<Item = &str> {
    name.split('/').flat_map(|p| p.split("::"))
}

fn library_name_part_ok(part: &str) -> bool {
    let mut bytes = part.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The last part of a library name, after its last `::` or `/`: `clone` for
/// `scarab-ci::source::clone`.
pub fn library_name_last_part(name: &str) -> &str {
    let after_slash = name.rsplit('/').next().unwrap_or(name);
    after_slash.rsplit("::").next().unwrap_or(after_slash)
}

// A library's `requires:`: the Scarab versions it works with. A library
// written for a newer Scarab may use syntax this build cannot parse, so
// `requires:` is read on its own, before the rest of the file
// (`requires_refusal`): a server outside the library's range refuses it by
// version rather than with a parse error.

/// The version of Scarab this build is: the workspace version, the same in
/// every crate. A development build reports the version in Cargo.toml.
const SCARAB_VERSION: &str = env!("CARGO_PKG_VERSION");

/// `requires:` as the strict parse of a library file accepts it. Its
/// content is checked by [`requires_refusal`], which runs first; this type
/// only lets the strict parse admit the key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requires {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scarab: Option<String>,
}

impl Requires {
    /// Whether no version before `floor` satisfies `requires.scarab`; `false`
    /// when it names no version. A requirement is an interval, and the least
    /// version in it is 0.0.0 or the least one some comparator admits, so
    /// checking those is enough.
    pub(crate) fn excludes_before(&self, floor: &semver::Version) -> bool {
        let Some(req) = self
            .scarab
            .as_deref()
            .and_then(|r| semver::VersionReq::parse(r.trim()).ok())
        else {
            return false;
        };
        let mut least = vec![semver::Version::new(0, 0, 0)];
        for c in &req.comparators {
            let (minor, patch) = (c.minor.unwrap_or(0), c.patch.unwrap_or(0));
            least.push(semver::Version::new(c.major, minor, patch));
            least.push(semver::Version::new(
                c.major,
                minor,
                patch.saturating_add(1),
            ));
            least.push(semver::Version::new(c.major, minor.saturating_add(1), 0));
            least.push(semver::Version::new(c.major.saturating_add(1), 0, 0));
        }
        !least.iter().any(|v| v < floor && req.matches(v))
    }
}

/// Why the library `src` cannot be used on this server, read from its
/// `requires:` alone: its `scarab` range excludes this version, or
/// `requires:` is malformed. The text follows the library's name ("library
/// `x` needs Scarab >=0.15.0; this Scarab is 0.14.0").
///
/// `None` when the file has no `requires:`, when it is in range, or when the
/// file is not YAML at all (the strict parse reports that). Not YAML at all
/// includes what the YAML reader refuses anywhere in the file, such as a key
/// written twice: a later Scarab refuses those too, so the parse error is
/// the right message. The version is
/// checked before the other keys under `requires:`, so a library that adds
/// a key a later Scarab knows still gets the version message here.
pub(crate) fn requires_refusal(src: &str) -> Option<String> {
    requires_refusal_on(src, SCARAB_VERSION)
}

/// [`requires_refusal`] on a build whose version is `version`.
pub(crate) fn requires_refusal_on(src: &str, version: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Shallow {
        #[serde(default)]
        requires: Option<serde_json::Value>,
    }
    let requires = scarab_yaml::from_str::<Shallow>(src).ok()?.requires?;
    let serde_json::Value::Object(map) = requires else {
        return Some(
            "has a `requires` that is not a map; write `requires: { scarab: \">=0.14.0\" }`"
                .to_string(),
        );
    };
    if let Some(range) = map.get("scarab") {
        if let Some(why) = requires_out_of_range(range, version) {
            return Some(why);
        }
    }
    map.keys().find(|k| *k != "scarab").map(|key| {
        format!(
            "has `requires.{}`, which Scarab does not know; the only key is `scarab`",
            shown(key.trim())
        )
    })
}

/// Why `requires.scarab: <range>` refuses this build, or `None` when it
/// matches.
fn requires_out_of_range(range: &serde_json::Value, version: &str) -> Option<String> {
    let Some(written) = range.as_str() else {
        return Some(
            "has a `requires.scarab` that is not a string; quote the requirement: \
             `scarab: \">=0.14.0\"`"
                .to_string(),
        );
    };
    let written = written.trim();
    // Quoted cut short: the range is the library author's text, and the
    // message reaches API errors and logs.
    let quoted = shown(written);
    let req = match semver::VersionReq::parse(written) {
        Ok(req) => req,
        Err(e) => {
            return Some(format!(
                "has `requires.scarab: {quoted}`, which is not a version requirement ({e}); \
                 write one such as \">=0.14.0\""
            ))
        }
    };
    // A pre-release build counts as its release: `0.14.0-rc.1` accepts
    // `>=0.14.0`. Plain semver would refuse it, and with it every library
    // that requires the release the build leads up to.
    let mut this = semver::Version::parse(version).expect("a Cargo package version is semver");
    this.pre = semver::Prerelease::EMPTY;
    (!req.matches(&this)).then(|| format!("needs Scarab {quoted}; this Scarab is {version}"))
}

/// What the server puts between a step id and a sidecar's index to name the
/// sidecar's log stream (`<step>::service-<i>`), and splits on to find the
/// step again. A compiled step id may not contain it: the stream of a step
/// `t[v=1]::service-0]` (a matrix value `1]::service-0`) would be read as a
/// sidecar of step `t[v=1]` and redacted with that step's values.
pub const SIDECAR_LOG_SEPARATOR: &str = "::service-";

/// Whether an invoke link is the clone library (ADR-0076 §9): an installed
/// library whose name's last part is `clone`
/// (`lib:scarab-ci::source::clone`, or a mirror's). The missing-checkout lint reads it. A name proves nothing about
/// where a library came from; this is a warning, and which Steps may hold a
/// forge credential is decided at Run creation from the installation's
/// content and source, never from its name.
pub fn is_clone_library(link: &OriginEntry) -> bool {
    link.kind == OriginKind::Library && library_name_last_part(&link.name) == "clone"
}
