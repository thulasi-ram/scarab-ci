//! A step in the IR: [`StepSpec`] and the blocks it carries (security,
//! services, secrets, cache, retry, matrix, gates), and the placement and
//! retention profiles a step names.

use crate::params::{Interface, OutputSpec, ParamType};
use crate::scope::{Guard, Scope};
use crate::{cel, params};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// One step. The step contract (ADR-0008) is an OCI `image` + a `command`; the
/// rest are DAG/placement modifiers. In authored YAML a step may carry a
/// [`matrix`](StepSpec::matrix); after [`compile_yaml`] that field is always
/// `None` and each concrete instance instead carries its
/// [`matrix_values`](StepSpec::matrix_values).
/// Its serde is derived with `remote = "Self"`: see its `Deserialize` impl
/// in `ir.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct StepSpec {
    pub id: String,
    /// OCI image the step runs in. Empty (and defaulted) for a [`gate`](StepSpec::gate)
    /// step, which launches nothing; required for every executed step (enforced
    /// by [`validate`]).
    #[serde(default)]
    pub image: String,
    /// If set, this is a **gate** step (ADR-0008's `kind: gate`): an image-less
    /// durable suspend point of its kind (`manual`/`timer`/`external`/`plugin`)
    /// and that kind's settings ([`Gate`]). It launches no unit; when its
    /// `needs` are satisfied it waits — holding only its dependents — until
    /// it resolves. The engine wiring is `Db::set_step_gate`. On an `invoke:
    /// plugin:` Step it holds only the plugin gate's settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<Gate>,
    /// Removed by ADR-0074 (a DeploymentGate's reference). Kept as raw data
    /// only so the Pipeline check can refuse it with [`RETIRED_DEPLOYMENTS`]
    /// instead of an unknown-field error, and so an IR stored before then
    /// still decodes. Nothing reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<serde_json::Value>,
    /// Removed by ADR-0076 §9: the `clone` Step kind, replaced by `invoke:
    /// lib:scarab-ci::source::clone`. Kept as raw data only so the Pipeline check
    /// can refuse it with [`RETIRED_CLONE`] instead of an unknown-field
    /// error. Nothing reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clone: Option<serde_json::Value>,
    /// The forge credential this Step asks for (ADR-0076 §9). Run creation
    /// refuses the Run when the Step may not have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_token: Option<ForgeToken>,
    /// The Step receives the Run's registry credential (ADR-0018, amendment
    /// of 2026-11-12): resolved when each Attempt launches from the
    /// `REGISTRY_AUTH` secret (a Step that the Environment admits, approved
    /// or with no approvers, uses the Run's Environment chain; any other Step
    /// uses the repository default, then the org default), else the
    /// credential the forge derives for its own registry, and mounted as a
    /// dockerconfigjson at `/scarab/registry/config.json` with
    /// `DOCKER_CONFIG` pointing at it. Never an environment variable. A
    /// fork pull request gets none, and the forge-derived credential reaches
    /// only a Step whose library the org trusts with forge credentials.
    ///
    /// A library Step may take it from one of its `boolean` inputs
    /// ([`RegistryAuth::Input`]); Run creation decides it
    /// ([`decide_registry_auth`](crate::decide_registry_auth)), and the Run
    /// stores the decided value.
    #[serde(default, skip_serializing_if = "RegistryAuth::is_unset")]
    pub registry_auth: RegistryAuth,
    /// Removed by the ADR-0018 amendment of 2026-11-12: the `build` Step
    /// kind, replaced by `invoke: lib:scarab-ci::image::build`. Kept as raw data
    /// only so the Pipeline check can refuse it with [`retired_build`]
    /// instead of an unknown-field error. Nothing reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<serde_json::Value>,
    /// If set, this is an **invoke** step (ADR-0038, ADR-0076 §1): the library
    /// it inlines *at compile time*, named with a prefix: `file:<path>` (a
    /// repo-relative library file, read at the caller's ref; no absolute
    /// paths, no `..`, no remote forms), `lib:<name>` (a library
    /// installed in the org) or `plugin:<installation>/<gate>` (not available
    /// yet). The step launches nothing itself; [`compile_with_libraries`]
    /// flattens the library's steps into the caller's DAG, id-namespaced by
    /// this step's id (`deploy/build`), with `needs` rewritten across the
    /// seam. After compile this field is always `None` (like `matrix`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoke: Option<String>,
    /// Inputs supplied to an invoked library (ADR-0038), `name → value`. Only
    /// meaningful on an [`invoke`](StepSpec::invoke) step. Validated at compile
    /// against the library's [`Interface::inputs`] (every required input present,
    /// no unknown extras), then injected into every inlined step as a
    /// `SCARAB_PARAM_<NAME>` env var (ADR-0008's param convention). Consumed by
    /// inlining — no compiled step retains it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub with: BTreeMap<String, String>,
    /// `gate_after` and `gate_expires_after` (below), moved under `gate:` by
    /// ADR-0091 §1. A Pipeline file writes them under `gate:`, and the
    /// Pipeline check refuses them here with the `gate:` line to write. A
    /// stored IR keeps them here, the shape a server from before ADR-0091
    /// reads (see `StepSpec`'s `Serialize` in `ir.rs`): decoding copies them
    /// into [`gate`](Self::gate). Nothing else reads them.
    #[serde(
        default,
        rename = "gate_after",
        skip_serializing_if = "Option::is_none"
    )]
    pub moved_gate_after: Option<serde_json::Value>,
    #[serde(
        default,
        rename = "gate_expires_after",
        skip_serializing_if = "Option::is_none"
    )]
    pub moved_gate_expires_after: Option<serde_json::Value>,
    /// A stored `gate:`'s `approve_when` (ADR-0091 §2), beside the flat keys
    /// above for the same reason. Decoding copies it into
    /// [`gate`](Self::gate); the Pipeline check refuses it in a Pipeline
    /// file, where it is written under `gate:`. Nothing else reads it.
    #[serde(
        default,
        rename = "approve_when",
        skip_serializing_if = "Option::is_none"
    )]
    pub flat_approve_when: Option<serde_json::Value>,
    /// Artifact publication globs (ADR-0052): which files under
    /// `/scarab/artifacts/` this step publishes as artifacts of record.
    /// Default (empty) = everything the step wrote there. `*` matches within
    /// a path segment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    /// `deploy: true` marks this Step as the one that deploys (ADR-0074 §2):
    /// its Run is a deploy Run, and the Run page marks the Step. Not allowed
    /// on a gate step, which runs nothing. Same effect as
    /// [`PipelineIr::deploy`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub deploy: bool,
    /// Entrypoint/command (empty = the image default).
    #[serde(default)]
    pub command: Vec<String>,
    /// Environment overrides for the step.
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// Secrets to resolve at launch (ADR-0014, 0037), each mounted as the
    /// file `/scarab/secrets/<name>`; an entry with `env: true` is also an
    /// environment variable ([`SecretRef`]). Resolved against the run's scope
    /// with `env → repo → org` inheritance; a fork-PR run is locked out and
    /// receives none. Only a Pipeline that names an `environment:` may list
    /// any (flow audit S2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<SecretRef>,
    /// The cloud identities this Step asks for by name (ADR-0090), each
    /// resolved like a secret against the Run's org, Project and
    /// Environment. Run creation refuses a name that resolves to nothing. In
    /// an Environment-governed Run an identity is the Environment's
    /// authority; in a Run with no Environment the Step gets one only when
    /// the Run builds the repository's own code. Only a Step written in the
    /// Pipeline file may name any: a library Step never does.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identities: Vec<String>,
    /// Privilege escalation this step *requests* above the hardened baseline
    /// (ADR-0039). Absent = the restricted default. A request carries no
    /// authority: `run-as-root` is self-service, but `add_capabilities` and
    /// `privileged` take effect only if the run's target Environment whitelists
    /// the image digest at admission (else the step is rejected, fail-closed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security: Option<StepSecurity>,
    #[serde(default)]
    pub needs: Needs,
    /// Explicit input workspaces: the subset of `needs` whose output
    /// workspace this step consumes. Absent = implicit-by-default (inherit every
    /// need's workspace). Naming a subset restricts what flows in *and* sharpens
    /// restart invalidation — the step's skip-if-unchanged signature is computed
    /// over exactly these inputs, so a change in a need it does not consume does
    /// not force it to re-run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Vec<String>>,
    /// Explicit output workspace paths: the workspace-relative paths
    /// this step publishes downstream. Absent = the whole workspace (the implicit
    /// default). Naming a subset restricts what flows and gives a precise output
    /// hash. Enforced by the post-step CAS snapshot on the live-workspace path
    /// (ADR-0029); authored + validated here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Vec<String>>,
    /// Keyed directory Cache (ADR-0065 s1): workspace-relative directories
    /// restored at Step start and saved at Step end, keyed by the blob hashes
    /// of declared key files (typically a lockfile). Best-effort and
    /// warm-only: a miss is slower and never wrong, and a cache dir never
    /// flows downstream via the workspace (it is pruned from the published
    /// root and rides the cache instead).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheSpec>,
    /// Per-step execution deadline in **seconds** (ADR-0047). Absent = the
    /// global default (1h). Enforced primarily by the backend (kubelet
    /// `activeDeadlineSeconds` / the local kill-timer — it survives
    /// control-plane downtime), with an engine-side backstop. Exceeding it is
    /// a `Timeout` failure: terminal unless the step opted into `retry:`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u32>,
    /// Opt-in retry policy (ADR-0020/0047): `retry: { on: failure, max: N }`.
    ///
    /// ⚠ **At-least-once:** retry re-runs the whole step at-least-once; enable
    /// only if the step is idempotent or fenced against a cooperating sink
    /// (ADR-0021). Non-cooperating side effects (a bare POST, an email) *will*
    /// double-fire on retry — no fence token can prevent that.
    ///
    /// Setting this is the author's assertion "this step is safe to re-run":
    /// it gates retry of *post-start* failures (post-start infra, step
    /// verdict, timeout). Never-started infra failures (image pull,
    /// unschedulable) auto-retry independently of this field — no side effect
    /// is possible when the process never ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<Retry>,
    /// Opt-in allowed failure: the exit codes with which this Step's failure
    /// does not fail its Run ([`AllowFailure`]). Decided after the `retry:`
    /// budget is spent. Not allowed on a gate, a `deploy: true` Step or an
    /// invoke step. A matrix Step's `allow_failure.when` is decided when the
    /// matrix expands, so a compiled Step never holds a `when`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_failure: Option<AllowFailure>,
    /// Authoring-only fan-out modifier; `None` on every compiled step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matrix: Option<Matrix>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<When>,
    /// `skip_when` (ADR-0094): a CEL condition decided once, when the Step
    /// is reached, before it launches or opens a wait. True skips it
    /// (**Skipped by condition**), and the Steps after it are Skipped as for
    /// any Skipped Step. It reads what a gate's `approve_when` reads, and
    /// must read `outputs` or `run.steps`. Allowed on a gate of any kind, a
    /// container Step and a plugin-gate `invoke:`; refused on a library
    /// `invoke:` and on a matrix Step that another Step needs. A plugin
    /// gate's condition is read in the scope of the invoke Step it was
    /// written on ([`skip_when_scope`](crate::skip_when_scope)). A Pipeline
    /// that uses it is stored with [`IR_VERSION_SKIP_WHEN`](crate::IR_VERSION_SKIP_WHEN).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_when: Option<String>,
    /// The scope [`skip_when`](Self::skip_when) alone reads, when it differs
    /// from the one its templates read: in the Pipeline file, a `skip_when`
    /// reads a matrix need as the list of its instances (ADR-0094 §3), and
    /// the Step's other templates and its `approve_when` keep reading it as
    /// before. Written only by the compiler, like [`scope`](Self::scope).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_scope: Option<Scope>,
    /// Placement targeting (ADR-0055): the names of the [`PlacementProfile`]s this
    /// step runs on, whose admin-defined k8s overlays are merged (in listed order)
    /// onto the step's Pod. Empty = the operator's `default` profile. The author
    /// **names profiles**, never raw k8s — so a pipeline carries no cluster
    /// topology (a bounded name-only reference) and no Kubernetes primitives.
    /// An invoke step may name them per library Step instead
    /// ([`PlacementProfiles::PerStep`]); a compiled Step holds a list.
    #[serde(default, skip_serializing_if = "PlacementProfiles::is_empty")]
    pub placement_profiles: PlacementProfiles,
    /// Requested compute resources (ADR-0055): exact `cpu`/`memory`, applied to the
    /// step container's requests/limits. Deliberately **not** named `size` tiers —
    /// state the specifics.
    #[serde(default)]
    pub resources: Resources,
    /// Governed placement escape hatch (ADR-0055): a raw pod-spec fragment
    /// strategic-merged **last** onto the generated Pod. Carries **no authority** —
    /// like a governed [`StepSecurity`] grant, it is admitted only if the run's
    /// target Environment permits raw overlays, else the run is rejected
    /// fail-closed. The `k8s_` prefix marks the backend-coupling (a pipeline using
    /// it will not run on the local/dev executor). For the rare *dynamic per-job*
    /// k8s need; static placement belongs in a [`PlacementProfile`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k8s_overlay: Option<serde_json::Value>,
    /// The concrete matrix coordinate this instance was expanded from (empty for
    /// steps authored without a matrix). Consumed later by CEL interpolation.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub matrix_values: BTreeMap<String, String>,
    /// Sidecar services: throwaway backing containers co-located in
    /// this Step's Pod, reachable at `localhost:<port>`. Each is a
    /// [`ServiceSpec`]; none is a `needs`-able DAG node. A matrixed Step's
    /// sidecars multiply per instance (each instance's Pod gets its own).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<ServiceSpec>,
    /// Shared-service opt-in (ADR-0058): the names of pipeline-level
    /// [`SharedServiceSpec`]s this Step reaches over the network. Each name must
    /// resolve to a declared pipeline service (enforced by [`validate`]). Opting
    /// in gets this Step three things: the NetworkPolicy hole to the service Pod,
    /// the cluster DNS path (`<name>:<port>`), and a scheduler **readiness gate**
    /// that holds the Step until the service's `ready:` probe passes. A Step with
    /// no `uses:` never waits on any shared service. Not a `needs` edge — a
    /// service is infrastructure *for* a Step, not a DAG node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
    /// The names of the results this Step declares it writes (ADR-0041 results,
    /// declared per ADR-0070 §7): each is `/scarab/results/<name>.json`. Not
    /// a filter — a Step that declares nothing keeps the open ADR-0041 map.
    /// A declaration is a contract, checked twice. At compile time every
    /// `${{ outputs.<this step>.<name> }}` read elsewhere in the Pipeline must
    /// name a result declared here, so a typo is rejected before any Run. At
    /// settle a Step that exits 0 fails if a declared result was not
    /// received (a `config` failure, never retried) or if what it wrote was
    /// not delivered to the server (post-start infra); a Step that declares
    /// none is not failed for a lost delivery, only told (git-bug 869e9e3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<String>,
    /// Removed by ADR-0074 (the Step's DeploymentRequests). Kept as raw data
    /// only so the Pipeline check can refuse it with [`RETIRED_DEPLOYMENTS`]
    /// and an IR stored before then still decodes. Nothing reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_requests: Option<serde_json::Value>,
    /// The invoke chain this Step (or gate) was inlined through, outermost
    /// first (ADR-0075 §2, ADR-0076 §1). Empty for a Step written in the
    /// Pipeline file itself. Written only by the compiler
    /// ([`compile_yaml_with_libs`]): an authored `origin` is a compile error,
    /// so a Pipeline cannot claim to come from somewhere it does not. The
    /// `run.create` PolicyCheckpoint reads it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub origin: Vec<OriginEntry>,
    /// What this Step's `${{ … }}` templates read (ADR-0076): set by the
    /// compiler on every Step and gate inlined from a library (its own
    /// inputs, a view of the library's Steps, its own coordinate), and on a
    /// Step in the Pipeline file that reads an invoke's exposed output.
    /// `None` renders `inputs` as the Run's launch parameters and `outputs`
    /// as the results of its direct needs. Written only by the compiler, like
    /// [`origin`](Self::origin): an authored `scope` is a compile error. It
    /// is read back from a stored IR, which stays self-describing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
    /// For a Step or gate inlined from a library, the `when:`s that decide
    /// whether it runs, each with the scope it was written in (ADR-0076).
    /// Its own [`when`](Self::when) is kept as written and is one of them.
    /// Written only by the compiler, like [`scope`](Self::scope).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guards: Vec<Guard>,
    /// For a `gate: plugin` node, the plugin gate it waits on (ADR-0076 §7):
    /// the installation that releases it, the gate's name in that plugin's
    /// manifest, and the outputs the plugin must return. Written only by the
    /// compiler from `invoke: plugin:<installation>/<gate>`, like
    /// [`origin`](Self::origin): an authored one is a compile error. The
    /// gate's inputs are its [`scope`](Self::scope)'s bindings, rendered when
    /// the gate is reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_gate: Option<PluginGateSpec>,
    /// For a `manual` gate of an Environment-governed Run, whether it is an
    /// **Environment approval gate** (ADR-0078 §1): `Some(true)` when a Step
    /// after it, through `needs`, uses the Environment's authority. Decided
    /// once, at Run creation, and stored with the Run, so a rerun never
    /// decides it again. Written only by Run creation, like
    /// [`origin`](Self::origin): an authored one is a compile error. `None`
    /// on every other Step, and on a gate of a Run created before the
    /// decision existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_approval_gate: Option<bool>,
}

/// What a `gate: plugin` node waits on (ADR-0076 §7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginGateSpec {
    /// The installation, in the Run's org, whose plugin releases the gate.
    pub installation: String,
    /// The gate's name in the plugin's manifest.
    pub gate: String,
    /// What the plugin returns on a release, each value of its type. A
    /// release must hold exactly these ([`check_gate_outputs`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<OutputSpec>,
}

impl PluginGateSpec {
    /// The Principal that may release the gate: `plugin:<installation>`.
    pub fn releaser(&self) -> String {
        format!("plugin:{}", self.installation)
    }
}

/// A gate a plugin installed in the caller's org declares (ADR-0076 §7), as
/// the caller hands it to the compiler: its interface, and the approved
/// manifest it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginGateDef {
    /// `inputs` are checked against the caller's `with:`; `outputs` are what
    /// the plugin returns.
    pub interface: Interface,
    /// SHA-256 of the installation's approved manifest, recorded as the
    /// gate's `origin` content hash.
    pub manifest_sha256: String,
}

/// A gate Step's `gate:` (ADR-0091 §1): the gate's kind, and the settings
/// that kind takes. Written as the kind alone (`gate: manual`) or as a map
/// (`gate: { kind: timer, after: 600 }`), whose unknown keys are refused.
/// A stored IR holds the kind alone, its settings flat beside it (see
/// `StepSpec`'s `Serialize` in `ir.rs`), and reads either. Which setting
/// a kind takes is [`validate`](crate::validate)'s to check. The map form's
/// serde is derived with `remote = "Self"`; the impls below add the short
/// form.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct Gate {
    /// `manual`, `timer`, `external` or `plugin`. Unset only on an `invoke:
    /// plugin:…` Step: its plugin sets it, and it compiles to `plugin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// `timer` only, required there: seconds to wait, from when its `needs`
    /// finished, before the gate releases itself (ADR-0008).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u32>,
    /// Opt-in expiry (ADR-0047), in seconds: the gate (and the Run) fails if
    /// still unreleased this long after its `needs` finished, on its own
    /// clock. Unset, it may wait forever; a plugin gate must set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_after: Option<u32>,
    /// `manual` only (ADR-0091 §2): a CEL condition decided once when the
    /// gate is reached. Only `true` approves it (**approved by
    /// condition**); anything else leaves it waiting for a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approve_when: Option<String>,
}

impl Gate {
    /// A gate of `kind` with no settings, as `gate: <kind>` is written.
    pub fn of_kind(kind: &str) -> Self {
        Gate {
            kind: Some(kind.to_string()),
            ..Gate::default()
        }
    }

    /// The gate's kind; `None` on an `invoke: plugin:` Step before it
    /// compiles.
    pub fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }
}

impl Serialize for Gate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.kind() {
            Some(kind) if *self == Gate::of_kind(kind) => serializer.serialize_str(kind),
            _ => Gate::serialize(self, serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Gate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct GateVisitor;
        impl<'de> Visitor<'de> for GateVisitor {
            type Value = Gate;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a gate kind, or a map of `kind` and the gate's settings")
            }

            fn visit_str<E: de::Error>(self, kind: &str) -> Result<Gate, E> {
                Ok(Gate::of_kind(kind))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Gate, A::Error> {
                Gate::deserialize(de::value::MapAccessDeserializer::new(map))
            }
        }
        deserializer.deserialize_any(GateVisitor)
    }
}

/// The longest `gate.expires_after` a plugin gate may set: 30 days, in
/// seconds. A plugin gate must end (ADR-0076 §7); without a cap, the largest
/// value (about 136 years) would make its expiry optional in practice.
pub const MAX_PLUGIN_GATE_EXPIRES_AFTER_SECS: u32 = 30 * 24 * 60 * 60;

/// The most bytes of output one plugin gate release may carry, as JSON: the
/// cap on a Step's results (ADR-0041).
pub const MAX_GATE_OUTPUT_BYTES: usize = 64 * 1024;

/// Check a plugin's outputs against what its gate declares (ADR-0076 §7):
/// exactly the declared names, each of its declared type (`string`,
/// `boolean` or `number`; nothing is converted), at most
/// [`MAX_GATE_OUTPUT_BYTES`] in all. What is returned is stored as the
/// gate's results; a downstream Step reads it as `${{ outputs.<gate>.<name>
/// }}`, a value from outside the Pipeline ([`ValueSource::Outside`]).
pub fn check_gate_outputs(
    declared: &[OutputSpec],
    got: &serde_json::Map<String, serde_json::Value>,
) -> Result<BTreeMap<String, serde_json::Value>, String> {
    let size = serde_json::to_vec(got)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if size > MAX_GATE_OUTPUT_BYTES {
        return Err(format!(
            "the outputs are {size} bytes; at most {MAX_GATE_OUTPUT_BYTES} are kept"
        ));
    }
    // Postgres `jsonb` cannot hold U+0000; refuse it here as a bad output
    // rather than fail the write.
    if let Some(k) = got.keys().find(|k| k.contains('\0')) {
        return Err(format!(
            "output name `{}` contains a NUL character",
            k.escape_debug()
        ));
    }
    let names = || {
        declared
            .iter()
            .map(|o| o.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Some(extra) = got.keys().find(|k| !declared.iter().any(|o| &o.name == *k)) {
        return Err(format!(
            "output `{}` is not one the gate declares (it declares: [{}])",
            extra.escape_debug(),
            names()
        ));
    }
    let mut out = BTreeMap::new();
    for o in declared {
        let Some(v) = got.get(&o.name) else {
            return Err(format!(
                "output `{}` is missing; a release returns every output the gate declares \
                 ([{}])",
                o.name,
                names()
            ));
        };
        let ok = match o.r#type {
            ParamType::String => v.is_string(),
            ParamType::Boolean => v.is_boolean(),
            ParamType::Number => v.is_number(),
            ParamType::Choice => false,
        };
        if !ok {
            return Err(format!(
                "output `{}` must be a {}, got `{}`",
                o.name,
                param_type_name(o.r#type),
                json_kind(v)
            ));
        }
        if v.as_str().is_some_and(|s| s.contains('\0')) {
            return Err(format!("output `{}` contains a NUL character", o.name));
        }
        out.insert(o.name.clone(), v.clone());
    }
    Ok(out)
}

/// The wire name of a [`ParamType`].
fn param_type_name(t: ParamType) -> &'static str {
    match t {
        ParamType::String => "string",
        ParamType::Boolean => "boolean",
        ParamType::Number => "number",
        ParamType::Choice => "choice",
    }
}

/// The JSON kind of `v`, for a message.
fn json_kind(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Check a plugin gate's declared [`Interface`] (ADR-0076 §7): its inputs as
/// any launch parameter's ([`params::validate_param_specs`]); its outputs
/// named as a result is (`[A-Za-z0-9_-]`, 1-64), distinct, and of a type
/// a release can be checked against (`string`, `boolean`, `number`).
/// Each problem is pushed onto `diagnostics`, prefixed with `what`.
pub fn validate_gate_interface(iface: &Interface, what: &str, diagnostics: &mut Vec<String>) {
    params::validate_param_specs(&iface.inputs, what, diagnostics);
    for p in &iface.inputs {
        if p.default
            .as_ref()
            .is_some_and(|d| d.to_string().contains("${{"))
        {
            diagnostics.push(format!(
                "{what}: input `{}` has a default holding `${{{{ … }}}}`; a default is a plain \
                 value",
                p.name
            ));
        }
    }
    let mut seen = BTreeSet::new();
    for o in &iface.outputs {
        let name_ok = !o.name.is_empty()
            && o.name.len() <= 64
            && o.name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !name_ok {
            diagnostics.push(format!(
                "{what}: output `{}` must be 1-64 of `A-Z`, `a-z`, `0-9`, `_`, `-`",
                o.name.escape_debug()
            ));
        }
        if !seen.insert(o.name.as_str()) {
            diagnostics.push(format!("{what}: output `{}` is declared twice", o.name));
        }
        if o.r#type == ParamType::Choice {
            diagnostics.push(format!(
                "{what}: output `{}` is a `choice`; an output is a `string`, `boolean` or \
                 `number`",
                o.name
            ));
        }
    }
}

/// The kind of one link in an invoke chain (ADR-0076). The compiler writes
/// [`File`](OriginKind::File) for `invoke: file:` and
/// [`Library`](OriginKind::Library) for `invoke: lib:`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginKind {
    /// A library file in the same repository (`.scarab/lib/…`).
    File,
    /// An installed library (ADR-0076).
    Library,
    /// A plugin's gate (ADR-0076).
    Plugin,
    /// The Environment approval gate an Environment added to the Run
    /// (ADR-0078 §2): `name` is the Environment, `content_hash` is empty.
    Environment,
    /// The Run-start approval gate the org's Fork Run approval setting adds
    /// in front of every root Step of a Run of fork code (ADR-0086 §9): a
    /// `manual` gate, `name` is the setting that applied, `content_hash` is
    /// empty. It is never an Environment approval gate
    /// ([`StepSpec::counts_as_environment_approval_gate`]). This release
    /// only reads it, so that it can load and hold such a Run created by a
    /// later release; nothing here writes it.
    ForkRunApprovalGate,
}

/// The wire name of [`OriginKind::ForkRunApprovalGate`], for code that reads
/// a stored IR as JSON.
pub const FORK_RUN_APPROVAL_GATE_KIND: &str = "fork_run_approval_gate";

/// One link of a compiled Step's [`origin`](StepSpec::origin).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginEntry {
    pub kind: OriginKind,
    /// For a `file` link, the repo-relative library path; for a `library`
    /// link, the installed library name.
    pub name: String,
    /// Where an installed library comes from (its git source and commit);
    /// `None` for a `file` link. Policies match a library by this, since the
    /// name is chosen at install (ADR-0076 §1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// SHA-256 of the library source, lowercase hex.
    pub content_hash: String,
}

/// SHA-256 of `bytes`, lowercase hex.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

impl StepSpec {
    /// Is this an image-less gate step (a durable suspend point)?
    pub fn is_gate(&self) -> bool {
        self.gate.is_some()
    }

    /// The kind of a gate Step (`manual`, `timer`, `external`, `plugin`).
    pub fn gate_kind(&self) -> Option<&str> {
        self.gate.as_ref().and_then(Gate::kind)
    }

    /// A gate's opt-in expiry, in seconds ([`Gate::expires_after`]).
    pub fn gate_expires_after(&self) -> Option<u32> {
        self.gate.as_ref().and_then(|g| g.expires_after)
    }

    /// In a Run an Environment governs, whether this Step is an
    /// **Environment approval gate** (ADR-0078 §1): a `manual` gate that Run
    /// creation marked one, or left unmarked. A gate is unmarked only in a
    /// Run created before the mark existed, when every `manual` gate of a
    /// governed Run needed the approvers, so it counts as one. A Fork Run
    /// approval gate never counts, whatever its mark.
    pub fn counts_as_environment_approval_gate(&self) -> bool {
        self.gate_kind() == Some("manual")
            && self.environment_approval_gate != Some(false)
            && !self.is_fork_run_approval_gate()
    }

    /// Whether this Step is the Run-start approval gate Fork Run approval
    /// added ([`OriginKind::ForkRunApprovalGate`]).
    pub fn is_fork_run_approval_gate(&self) -> bool {
        self.origin
            .iter()
            .any(|link| link.kind == OriginKind::ForkRunApprovalGate)
    }

    /// Is this an image-less invoke step (a compile-time library inline point)?
    /// True only in authored YAML — [`compile_yaml_with_libs`] resolves every
    /// invoke step away, so a compiled IR never contains one.
    pub fn is_invoke(&self) -> bool {
        self.invoke.is_some()
    }

    /// The sandbox this Step asks for (`security.sandbox`), if any.
    pub fn sandbox(&self) -> Option<Sandbox> {
        self.security.as_ref().and_then(|s| s.sandbox)
    }

    /// Whether the library that defines this Step (the last link of its
    /// `origin`) is an installed library: `false` for a Step written in the
    /// Pipeline file or in a `file:` library, which are the repository's own
    /// code.
    pub fn from_installed_library(&self) -> bool {
        self.origin
            .last()
            .is_some_and(|link| link.kind == OriginKind::Library)
    }
}

/// The privilege escalation a step requests above the hardened "restricted"
/// baseline (ADR-0039). This is the author's *request*; the Environment's
/// whitelist decides what is actually admitted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepSecurity {
    /// Run as uid 0 (opt out of the baseline `runAsNonRoot`). Self-service —
    /// root inside the caps-dropped, unprivileged, seccomp-confined sandbox does
    /// not escape it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub run_as_root: bool,
    /// Run as this uid, for an image whose default user is root but whose
    /// program runs as any user. A non-zero uid is not a grant: the
    /// container still runs as non-root. `0` asks for root and is the same
    /// request as [`run_as_root`](Self::run_as_root) (see
    /// [`runs_as_root`](Self::runs_as_root)); the two cannot both be set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as_user: Option<u32>,
    /// Linux capabilities to add (e.g. `NET_ADMIN`). Governed: each must be
    /// whitelisted for the image digest by the Environment admin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_capabilities: Vec<String>,
    /// Run as a privileged container. Governed and digest-keyed forever — the
    /// node-escape hammer.
    #[serde(default, skip_serializing_if = "is_false")]
    pub privileged: bool,
    /// The sandbox this Step runs in (ADR-0018, amendment of 2026-11-12).
    /// Only a Step from an installed library may ask for one, and Run
    /// creation admits it only when the org trusts that library's source
    /// for the sandbox. It cannot be combined with `run_as_root`,
    /// `run_as_user`, `add_capabilities` or `privileged`. Not an ADR-0039 grant:
    /// [`is_baseline`](Self::is_baseline) does not count it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Sandbox>,
}

impl StepSecurity {
    /// Does this request any escalation at all? A non-zero
    /// [`run_as_user`](Self::run_as_user) is not one.
    pub fn is_baseline(&self) -> bool {
        !self.runs_as_root() && !self.privileged && self.add_capabilities.is_empty()
    }

    /// Whether the Step asks to run as uid 0, by `run_as_root: true` or by
    /// `run_as_user: 0`. Both are the one `run-as-root` request: admission,
    /// Policies and the executor read this, never the two fields.
    pub fn runs_as_root(&self) -> bool {
        self.run_as_root || self.run_as_user == Some(0)
    }

    /// The non-zero uid the Step names, which the executor sets as the
    /// container's `runAsUser`. `None` for `run_as_user: 0`, which is
    /// [`runs_as_root`](Self::runs_as_root) and reaches the executor only as
    /// an admitted `run-as-root` grant.
    pub fn non_root_uid(&self) -> Option<u32> {
        self.run_as_user.filter(|&uid| uid != 0)
    }
}

/// A sandbox a Step may run in (ADR-0018, amendment of 2026-11-12). Each
/// value is a fixed Pod shape the executor applies; an author picks one by
/// name and sets nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sandbox {
    /// What rootless BuildKit needs: uid 1000, not root, not privileged,
    /// privilege escalation allowed (for the setuid `newuidmap`), seccomp
    /// `Unconfined` and AppArmor `unconfined`.
    #[serde(rename = "rootless-buildkit")]
    RootlessBuildkit,
}

impl Sandbox {
    /// The name an author writes, and the one Policies read.
    pub fn as_str(self) -> &'static str {
        match self {
            Sandbox::RootlessBuildkit => "rootless-buildkit",
        }
    }
}

pub(crate) fn is_false(b: &bool) -> bool {
    !*b
}

/// A Step's `registry_auth`: `true`, `false`, or, in a library only, exactly
/// `${{ inputs.<name> }}` for one of its `boolean` inputs, so a build with
/// `push: false` does not ask for the registry credential. Run creation
/// decides an input's value in the library's scope, as it decides the
/// library's `when:`s ([`decide_registry_auth`](crate::decide_registry_auth)),
/// and the Run stores [`Fixed`](Self::Fixed). An IR stored before the input
/// form existed holds a bool, which reads unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryAuth {
    /// Written `true` or `false`, or decided at Run creation.
    Fixed(bool),
    /// The text written in place of a bool. Valid only when it is exactly
    /// `${{ inputs.<name> }}` in a library and the input is a `boolean`;
    /// the compiler refuses it anywhere else.
    Input(String),
}

impl Default for RegistryAuth {
    fn default() -> Self {
        RegistryAuth::Fixed(false)
    }
}

impl From<bool> for RegistryAuth {
    fn from(b: bool) -> Self {
        RegistryAuth::Fixed(b)
    }
}

impl RegistryAuth {
    /// Whether the Step asks for the registry credential. A Step whose
    /// value is an input not decided yet asks: a check made before Run
    /// creation decides it treats the Step as one that may hold the
    /// credential.
    pub fn asks(&self) -> bool {
        !matches!(self, RegistryAuth::Fixed(false))
    }

    /// `false` as written or as decided: the field is left out of the IR.
    pub(crate) fn is_unset(&self) -> bool {
        !self.asks()
    }

    /// The input the value is taken from, when it is written as exactly
    /// `${{ inputs.<name> }}`.
    pub(crate) fn input_name(&self) -> Option<String> {
        match self {
            RegistryAuth::Fixed(_) => None,
            RegistryAuth::Input(text) => exact_input_name(text),
        }
    }
}

impl Serialize for RegistryAuth {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            RegistryAuth::Fixed(b) => b.serialize(serializer),
            RegistryAuth::Input(t) => t.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for RegistryAuth {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FormVisitor;
        impl<'de> serde::de::Visitor<'de> for FormVisitor {
            type Value = RegistryAuth;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "`true`, `false`, or (in a library) `${{ inputs.<name> }}` for a `boolean` \
                     input",
                )
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<RegistryAuth, E> {
                Ok(RegistryAuth::Fixed(v))
            }
            // Any text is kept, so the compiler's refusal can name the Step.
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<RegistryAuth, E> {
                Ok(RegistryAuth::Input(v.to_string()))
            }
        }
        deserializer.deserialize_any(FormVisitor)
    }
}

/// A **sidecar service** (ADR-0058): a throwaway backing container co-located
/// inside the declaring Step's Pod, reachable at `localhost:<port>`, alive only
/// for that one Step's execution. It reuses ADR-0042's native-sidecar machinery
/// and is **fenced by inheritance** — it shares the Step's Attempt identity and
/// teardown, dies with the Pod, and is re-created fresh on every Attempt. A
/// service is **not** a `needs`-able DAG node: it is infrastructure *for* a Step,
/// not a Step (no id, no exit code, no Attempt of its own). Its image is
/// author-supplied and no more trusted than a step image — it runs under the
/// ADR-0039 restricted baseline; the `run-as-root` self-service grant applies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSpec {
    /// The OCI image (e.g. `postgres:16`). Serde-defaulted so an absent image
    /// surfaces as a validation diagnostic, not a parse error.
    #[serde(default)]
    pub image: String,
    /// Optional command (entrypoint) override — the image default when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Optional args appended after the command/entrypoint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Environment for the service container, authored as a map
    /// (`env: { POSTGRES_PASSWORD: test }`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Container ports the service listens on (all reachable at `localhost:<p>`).
    /// The **first** port is the default target of a `tcp` readiness probe.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<u16>,
    /// Optional readiness probe: gates the Step's **main** container start until
    /// the service is ready (ADR-0058). Absent = a TCP-connect on the first
    /// declared [`port`](ServiceSpec::ports); if no port is declared either, the
    /// main container starts immediately (no gate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<ReadyProbe>,
    /// Pin the service image's built-in **non-root** uid (e.g. `999` for the
    /// official `postgres` image) so the service starts under the restricted
    /// baseline without any grant. Applied as the container
    /// `runAsUser`/`runAsGroup` AND the Pod-level `fsGroup`, so the service's
    /// `emptyDir` data volume is group-writable — the standard k8s non-root
    /// pattern (ADR-0058 governance). Ignored when [`run_as_root`](Self::run_as_root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as_user: Option<u32>,
    /// Self-service escape hatch (mirrors [`StepSecurity::run_as_root`]): run the
    /// service as uid 0. Sandbox-bound — caps-dropped, unprivileged,
    /// seccomp-confined — so root here does not escape. Default `false`: the
    /// restricted non-root baseline. Deliberately *not* the default path.
    #[serde(default, skip_serializing_if = "is_false")]
    pub run_as_root: bool,
}

impl ServiceSpec {
    /// Whether the service runs as uid 0, by `run_as_root: true` or by
    /// `run_as_user: 0`: one self-service request, which the executor applies
    /// without `runAsNonRoot` (as [`StepSecurity::runs_as_root`] for a Step).
    pub fn runs_as_root(&self) -> bool {
        self.run_as_root || self.run_as_user == Some(0)
    }
}

/// A service's `run_as_root: true` beside a non-zero `run_as_user`: a
/// diagnostic, as for a Step's `security` block. `run_as_user: 0` is the
/// `run_as_root` request, so `run_as_root: true` with `run_as_user: 0` agree
/// and compile, as the pair did before this check.
pub(crate) fn validate_service_uid(svc: &ServiceSpec, what: &str, diagnostics: &mut Vec<String>) {
    if svc.run_as_root && svc.run_as_user.is_some_and(|uid| uid != 0) {
        diagnostics.push(format!(
            "{what}: a service's non-zero `run_as_user` contradicts its `run_as_root: true` \
             (`run_as_user: 0` is the same request as `run_as_root: true`)"
        ));
    }
}

/// A sidecar service's readiness probe (ADR-0058), authored as a one-key map:
/// `tcp` is the default form (`ready: { tcp: 5432 }`); `exec`
/// (`ready: { exec: [pg_isready] }`) and `http` (`ready: { http: { port, path } }`)
/// are also allowed. Exactly one form must be set (enforced by [`validate`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadyProbe {
    /// Ready when a TCP connection to this port succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp: Option<u16>,
    /// Ready when this command, run inside the service container, exits 0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exec: Vec<String>,
    /// Ready on a 2xx/3xx from an HTTP GET.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<HttpReady>,
}

impl ReadyProbe {
    /// How many probe forms this authored probe sets (must be exactly 1).
    pub(crate) fn forms_set(&self) -> usize {
        self.tcp.is_some() as usize
            + (!self.exec.is_empty()) as usize
            + self.http.is_some() as usize
    }
}

/// The `http` form of a [`ReadyProbe`] (ADR-0058).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpReady {
    /// Port to GET.
    pub port: u16,
    /// Request path (default `/`).
    #[serde(default = "default_http_path")]
    pub path: String,
}

fn default_http_path() -> String {
    "/".to_string()
}

/// A **shared service** (ADR-0058): a pipeline-level, Run-scoped standalone
/// service instance that Steps opt into via [`StepSpec::uses`]. It reuses the
/// slice-1 [`ServiceSpec`] shape (image/command/args/env/ports/`ready:`) and adds
/// the `name` that becomes both the opt-in key and the hostname a consuming
/// Step resolves through its Pod's hosts file (`<name>:<port>`). Distinct from a per-Step sidecar: a shared service is a
/// standalone Pod + k8s Service reachable across Pods (scoped by NetworkPolicy to
/// the opt-in Pods only), born eagerly at Run start and torn down at Run/Take
/// terminal — a fresh instance per Take, never shared across Takes. It is **not**
/// a `needs`-able DAG node and is explicitly *unfenced* external state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SharedServiceSpec {
    /// The service name — the opt-in key a Step names in `uses:` and the cluster
    /// DNS hostname (`<name>:<port>`). Must be non-empty, unique across the
    /// pipeline's services, and DNS-label-safe (enforced by [`validate`]).
    #[serde(default)]
    pub name: String,
    /// The reused slice-1 service shape (image/command/args/env/ports/`ready:`).
    #[serde(flatten)]
    pub spec: ServiceSpec,
}

/// Hand-written because `flatten` and `deny_unknown_fields` are mutually
/// exclusive in serde, in a way that fails **open**: serde's flatten machinery
/// forwards only the keys the flattened struct declares, so a stray key on a
/// shared service never reaches [`ServiceSpec`]'s `deny_unknown_fields` and is
/// silently dropped. That is the exact silent facade the attribute exists to
/// stop, and this is the one level of the schema where the derive could not
/// deliver it.
///
/// So `name` is lifted off first and the remainder handed to [`ServiceSpec`]
/// itself, which keeps ONE authority for what a service may declare: a field
/// added there is accepted here the same day, with no second list to drift
/// (`a_shared_service_accepts_every_field_a_sidecar_service_declares` holds
/// that).
impl<'de> Deserialize<'de> for SharedServiceSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        let mut value = serde_json::Value::deserialize(deserializer)?;
        let name = {
            let map = value
                .as_object_mut()
                .ok_or_else(|| D::Error::custom("a shared service must be a map"))?;
            match map.remove("name") {
                // Absent stays a validation diagnostic ("service has no name"),
                // not a parse error — the same choice `ServiceSpec` makes for a
                // missing `image`.
                None | Some(serde_json::Value::Null) => String::new(),
                Some(serde_json::Value::String(s)) => s,
                Some(other) => {
                    return Err(D::Error::custom(format!(
                        "shared service `name` must be a string, found `{other}`"
                    )))
                }
            }
        };
        let spec = ServiceSpec::deserialize(value).map_err(D::Error::custom)?;
        Ok(SharedServiceSpec { name, spec })
    }
}

/// The forge credential a Step asks for (ADR-0076 §9): `forge_token: read`
/// or `forge_token: write`. Core mints it when each Attempt launches and
/// mounts it as two files, `/scarab/secrets/forge-token` and
/// `/scarab/secrets/forge-username`, never as an environment variable.
/// Run creation decides whether the Step may have it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForgeToken {
    /// Read the Run's repository. A fork pull request always gets this.
    Read,
    /// Push to the Run's repository. Only a forge that mints short-lived
    /// tokens (GitHub App mode) can give it.
    Write,
}

impl ForgeToken {
    pub fn as_str(self) -> &'static str {
        match self {
            ForgeToken::Read => "read",
            ForgeToken::Write => "write",
        }
    }
}

/// The longest cloud identity name, in characters (ADR-0090).
pub const MAX_CLOUD_IDENTITY_NAME_CHARS: usize = 63;

/// The most cloud identities one Step may ask for.
pub const MAX_STEP_IDENTITIES: usize = 8;

/// Whether `name` is a cloud identity name (ADR-0090):
/// `[a-z0-9][a-z0-9-]{0,62}`. The rule lives where a Step names an identity,
/// and the cloud identity record checks its own name with it, so the two
/// never disagree.
pub fn is_cloud_identity_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && name.len() <= MAX_CLOUD_IDENTITY_NAME_CHARS
}

/// The directory a Step's cloud identity tokens are mounted in (ADR-0090):
/// one directory per identity, holding its token as the file `token`.
pub const CLOUD_IDENTITY_DIR: &str = "/scarab/identity";

/// The prefix of the env names that point a Step at its cloud identity
/// tokens, one per identity ([`cloud_identity_token_env`]).
pub const CLOUD_IDENTITY_ENV_PREFIX: &str = "SCARAB_IDENTITY_";

/// The file a Step reads the token of its cloud identity `name` from:
/// `/scarab/identity/<name>/token`. Scarab replaces it at half its life.
pub fn cloud_identity_token_file(name: &str) -> String {
    format!("{CLOUD_IDENTITY_DIR}/{name}/token")
}

/// The file a Step's SDK reads the credential document of its `certificate`
/// cloud identity `name` from, through the credential server:
/// `/scarab/identity/<name>/credentials.json`. The plugin that serves the
/// identity made the document; Scarab replaces it before it expires.
pub fn cloud_identity_credentials_file(name: &str) -> String {
    format!("{CLOUD_IDENTITY_DIR}/{name}/credentials.json")
}

/// The port the credential server listens on inside a Step's Pod, on
/// `127.0.0.1` only. It starts before any service container, so none can
/// take the port first. Chosen below the Linux ephemeral range
/// (32768-60999) and away from the ports common services use.
pub const CLOUD_IDENTITY_CREDENTIAL_SERVER_PORT: u16 = 29090;

/// The file the credential server's token is in, mounted in the Step
/// container only: a process asking the credential server for a
/// credential document presents it. The name starts with `.`, so no
/// identity directory (`[a-z0-9]…`) is ever this path.
pub const CLOUD_IDENTITY_SERVER_TOKEN_FILE: &str = "/scarab/identity/.server-token";

/// The address the credential server serves the credential document of the
/// `certificate` cloud identity `name` at:
/// `http://127.0.0.1:<port>/<name>`.
pub fn cloud_identity_credential_server_url(name: &str) -> String {
    format!("http://127.0.0.1:{CLOUD_IDENTITY_CREDENTIAL_SERVER_PORT}/{name}")
}

/// The env name that holds [`cloud_identity_token_file`] for the cloud
/// identity `name`: `SCARAB_IDENTITY_<NAME>_TOKEN_FILE`, the name upper-cased
/// with `-` as `_`. A name has no `_`, so two names never share one.
pub fn cloud_identity_token_env(name: &str) -> String {
    format!(
        "{CLOUD_IDENTITY_ENV_PREFIX}{}_TOKEN_FILE",
        name.to_ascii_uppercase().replace('-', "_")
    )
}

/// The directory a Step's secrets are mounted in, one file per secret
/// (ADR-0014): `/scarab/secrets/<name>`. The forge credential's two files
/// live there too.
pub const SECRETS_DIR: &str = "/scarab/secrets";

/// The file the forge credential's token is mounted as, in [`SECRETS_DIR`].
pub const FORGE_TOKEN_FILE: &str = "forge-token";

/// The file the forge credential's username is mounted as, in [`SECRETS_DIR`].
pub const FORGE_USERNAME_FILE: &str = "forge-username";

/// File names in [`SECRETS_DIR`] that Scarab writes itself. A secret with
/// one of these names would replace Scarab's file, so the Pipeline check
/// refuses it.
pub const RESERVED_SECRET_FILES: [&str; 2] = [FORGE_TOKEN_FILE, FORGE_USERNAME_FILE];

/// One entry of a Step's `secrets:` list. Written as a bare name (`TOKEN`),
/// the secret is a file only, `/scarab/secrets/TOKEN`. Written as
/// `{ name: TOKEN, env: true }`, it is also the environment variable
/// `TOKEN`, which the k8s executor fills from the Pod's Secret
/// (`valueFrom.secretKeyRef`), never as a value in the Pod spec.
///
/// Serialized as the bare name when `env` is false, so an IR stored before
/// the map form existed reads the same, and reads as file-only.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SecretRef {
    pub name: String,
    /// Also set the environment variable `name` to the value.
    pub env: bool,
}

impl SecretRef {
    /// A secret delivered as a file only.
    pub fn file(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            env: false,
        }
    }

    /// A secret delivered as a file and as the environment variable `name`.
    pub fn file_and_env(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            env: true,
        }
    }
}

impl From<&str> for SecretRef {
    fn from(name: &str) -> Self {
        Self::file(name)
    }
}

impl From<String> for SecretRef {
    fn from(name: String) -> Self {
        Self::file(name)
    }
}

impl Serialize for SecretRef {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.env {
            use serde::ser::SerializeStruct;
            let mut st = s.serialize_struct("SecretRef", 2)?;
            st.serialize_field("name", &self.name)?;
            st.serialize_field("env", &self.env)?;
            st.end()
        } else {
            s.serialize_str(&self.name)
        }
    }
}

impl<'de> Deserialize<'de> for SecretRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Entry {
            name: String,
            #[serde(default)]
            env: bool,
        }
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = SecretRef;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a secret name, or `{ name: NAME, env: true }`")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<SecretRef, E> {
                Ok(SecretRef::file(v))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<SecretRef, A::Error> {
                let e = Entry::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(SecretRef {
                    name: e.name,
                    env: e.env,
                })
            }
        }
        d.deserialize_any(Visitor)
    }
}

/// Whether `name` can be a secret's file name in [`SECRETS_DIR`] and a key
/// of the Kubernetes Secret that holds it: letters, digits, `-`, `_` and
/// `.`, not starting with `.` (the kubelet keeps its own `..data` entries
/// there), at most 253 bytes.
pub fn is_secret_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Whether `name` is an environment variable name a shell can read as
/// `$name`: letters, digits and `_`, not starting with a digit.
pub fn is_env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A step's keyed directory Cache declaration (ADR-0065 s1):
/// `cache: { dirs: [node_modules], key: [package-lock.json] }`.
///
/// `dirs` are the workspace-relative directories to restore/save; `key` names
/// the files whose **blob hashes** (from the input snapshots' tree entries —
/// no content reads) key the cache, scoped by project. Both lists are
/// required and validated by [`validate`]: workspace-relative, no `..`, no
/// `.git*`, no `=`/`,` in dir names (they ride a `dir=root,…` env), no mutual
/// prefix-overlap among dirs, and no overlap with the step's `outputs:` (a
/// cached dir is scratch — publishing it too would be a self-contradictory
/// label plan). `CARGO_HOME=/workspace/.cargo` is the documented pattern for
/// tool caches that default to `$HOME`; dirs outside the workspace are
/// deliberately unsupported in v1.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheSpec {
    /// Workspace-relative directories to cache.
    #[serde(default)]
    pub dirs: Vec<String>,
    /// Workspace-relative files whose blob hashes form the cache key.
    #[serde(default)]
    pub key: Vec<String>,
}

/// A step's opt-in retry policy (ADR-0020 syntax, ADR-0047 semantics).
///
/// ⚠ **At-least-once warning** (surfaced verbatim to authors): *retry re-runs
/// the whole step at-least-once; enable only if the step is idempotent or
/// fenced against a cooperating sink.*
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retry {
    /// Which failures the author's assertion covers. `failure` (the default
    /// and only value today) selects every *post-start* class: post-start
    /// infra, step verdict, and timeout. Never-started infra retries
    /// automatically regardless.
    #[serde(default)]
    pub on: RetryOn,
    /// The re-run budget: up to `max` additional attempts after the first.
    /// Bounded by [`validate`] to 1..=10 — a liveness bound, not a safety one
    /// (ADR-0047): side-effect safety remains at-least-once.
    pub max: u32,
}

/// The failure selector of a [`Retry`] policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RetryOn {
    /// Any post-start failure: post-start infra, step verdict, or timeout.
    #[default]
    Failure,
}

/// A Step's allowed failure (ADR-0088): a failure with one of these exit
/// codes is still `Failed` on record, and does not fail the Run. Only the
/// Step's own exit counts: a timeout, an infra, config or missing-input
/// failure and a cancellation always fail the Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllowFailure {
    /// The exit codes allowed: a list of codes from 1 to 127, or `any` for
    /// 1 to 125. Required.
    pub exit_codes: ExitCodes,
    /// On a matrix Step only: a CEL predicate over the dimensions, decided
    /// when the matrix expands, as `exclude:` is. An instance where it holds
    /// keeps `allow_failure` (without `when`); any other gets none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}

impl AllowFailure {
    /// Whether a Step that exited with `code` failed in a way its author
    /// allowed.
    pub fn allows(&self, code: i32) -> bool {
        self.exit_codes.allows(code)
    }
}

/// The highest exit code an [`AllowFailure`] may name. A process killed by a
/// signal exits with 128 plus the signal's number (a SIGKILL is 137), so a
/// code above this is a crash, never a verdict.
pub const MAX_ALLOWED_EXIT_CODE: i32 = 127;

/// The highest exit code `any` allows. A shell exits 126 when the command
/// cannot be run and 127 when it is not found: the Step never ran, so `any`
/// leaves them out. A list may still name them.
pub const MAX_ANY_EXIT_CODE: i32 = 125;

/// The exit codes of an [`AllowFailure`]: written `any` (1 to
/// [`MAX_ANY_EXIT_CODE`]) or as a list of codes (1 to
/// [`MAX_ALLOWED_EXIT_CODE`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitCodes {
    /// Every code from 1 to [`MAX_ANY_EXIT_CODE`].
    Any,
    /// These codes. Signed, so that a `0` or a negative code reaches the
    /// compiler's message instead of a parse error.
    Codes(Vec<i32>),
}

impl ExitCodes {
    /// Whether `code` is allowed. A code outside 1 to
    /// [`MAX_ALLOWED_EXIT_CODE`] never is, even when listed: the compiler
    /// refuses such a list, and a stored one must not allow a signal death.
    pub fn allows(&self, code: i32) -> bool {
        match self {
            ExitCodes::Any => (1..=MAX_ANY_EXIT_CODE).contains(&code),
            ExitCodes::Codes(codes) => {
                (1..=MAX_ALLOWED_EXIT_CODE).contains(&code) && codes.contains(&code)
            }
        }
    }
}

impl Serialize for ExitCodes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ExitCodes::Any => serializer.serialize_str("any"),
            ExitCodes::Codes(codes) => codes.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ExitCodes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CodesVisitor;
        impl<'de> serde::de::Visitor<'de> for CodesVisitor {
            type Value = ExitCodes;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("`any`, or a list of exit codes such as `[1, 2]`")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<ExitCodes, A::Error> {
                Vec::<i32>::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
                    .map(ExitCodes::Codes)
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<ExitCodes, E> {
                if v == "any" {
                    Ok(ExitCodes::Any)
                } else {
                    Err(E::invalid_value(serde::de::Unexpected::Str(v), &self))
                }
            }
        }
        deserializer.deserialize_any(CodesVisitor)
    }
}

/// The upstream steps this step depends on (its DAG edges).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Needs(pub Vec<String>);

/// A build matrix that fans a single spec into many concrete steps. Expanded to
/// the cartesian product of its `dimensions` at submit time (ADR-0023), minus
/// any combination for which an `exclude` CEL predicate holds. Predicates are
/// evaluated against the combination's own coordinate (each dimension bound as a
/// variable), so expansion stays fully static. In a library, a dimension may
/// be written as `"${{ inputs.<name> }}"` instead of a list
/// ([`MatrixDimension::Input`]): its values are that input's, known when the
/// library is inlined, before the matrix expands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Matrix {
    pub dimensions: BTreeMap<String, MatrixDimension>,
    /// CEL predicates over the dimension variables; a combination is dropped if
    /// any predicate is true (e.g. `os == 'windows' && arch == 'arm64'`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// The placement profiles of single instances, from the coordinate keys
    /// of the invoke step that inlined this library Step
    /// (`"build[arch=linux/arm64]": [arm64]`). Written only by the compiler
    /// and applied when the matrix expands, so every compiled Step holds a
    /// plain list. Never read from or written to a file.
    #[serde(skip)]
    pub(crate) placement: Vec<CoordinatePlacement>,
}

/// One coordinate key of an invoke step's per-Step `placement_profiles`
/// map, checked at inlining: the instances it places and their profiles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CoordinatePlacement {
    /// The key as written, for diagnostics.
    pub(crate) key: String,
    /// The dimension values an instance must have to be placed by it.
    pub(crate) coordinate: BTreeMap<String, String>,
    pub(crate) profiles: Vec<String>,
}

/// The values of one matrix dimension: a list, or, in a library only,
/// exactly `${{ inputs.<name> }}`, which the compiler replaces with the
/// values of that input when the library is inlined (the caller's literal
/// `with:` value or the input's default, split on commas and whitespace).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatrixDimension {
    /// The dimension's values, in order.
    Values(Vec<String>),
    /// The text written in place of a list. Resolved at inlining when it is
    /// `${{ inputs.<name> }}` in a library; refused anywhere else.
    Input(String),
}

impl MatrixDimension {
    /// The values, once the dimension is a list.
    pub fn values(&self) -> Option<&[String]> {
        match self {
            MatrixDimension::Values(v) => Some(v),
            MatrixDimension::Input(_) => None,
        }
    }
}

impl From<Vec<String>> for MatrixDimension {
    fn from(values: Vec<String>) -> Self {
        MatrixDimension::Values(values)
    }
}

impl Serialize for MatrixDimension {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            MatrixDimension::Values(v) => v.serialize(serializer),
            MatrixDimension::Input(t) => t.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for MatrixDimension {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FormVisitor;
        impl<'de> serde::de::Visitor<'de> for FormVisitor {
            type Value = MatrixDimension;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "a list of matrix values, or (in a library) `${{ inputs.<name> }}` to take \
                     them from an input",
                )
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<MatrixDimension, A::Error> {
                Vec::<String>::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
                    .map(MatrixDimension::Values)
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<MatrixDimension, E> {
                Ok(MatrixDimension::Input(v.to_string()))
            }
        }
        deserializer.deserialize_any(FormVisitor)
    }
}

/// The input a matrix dimension or a `registry_auth` written as text reads:
/// `name` when the text is exactly one `${{ inputs.<name> }}` and nothing else.
pub(crate) fn exact_input_name(text: &str) -> Option<String> {
    let (found, unterminated) = cel::scan_interpolations(text);
    match (found.as_slice(), unterminated) {
        ([only], None) if only.outer == (0..text.len()) => {
            match cel::path(text[only.inner.clone()].trim())?.as_slice() {
                [var, name] if var == "inputs" => Some(name.clone()),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A conditional guard, expressed as a CEL expression (kept as a raw string
/// here; evaluated by the [`cel`] submodule).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct When(pub String);

/// A Step's `placement_profiles` (ADR-0055): the [`PlacementProfile`] names
/// it runs on. Written as a list on any Step. An invoke step may instead
/// write a map from a Step id of the library it invokes to that Step's list
/// (`{ image: [arm64], push: [ecr-push] }`), so each library Step gets its
/// own profiles; inlining resolves the map, and a compiled Step always holds
/// a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlacementProfiles {
    /// The same profiles for the Step, or for every Step an invoke inlines.
    List(Vec<String>),
    /// An invoke step's profiles per library Step id.
    PerStep(BTreeMap<String, Vec<String>>),
}

impl Default for PlacementProfiles {
    fn default() -> Self {
        PlacementProfiles::List(Vec::new())
    }
}

impl From<Vec<String>> for PlacementProfiles {
    fn from(list: Vec<String>) -> Self {
        PlacementProfiles::List(list)
    }
}

impl PlacementProfiles {
    /// No profile is named, in either form.
    pub fn is_empty(&self) -> bool {
        match self {
            PlacementProfiles::List(l) => l.is_empty(),
            PlacementProfiles::PerStep(m) => m.is_empty(),
        }
    }

    /// The list a Step runs on. A map (which only an invoke step holds
    /// before inlining) names no profile for the invoke step itself.
    pub fn as_list(&self) -> &[String] {
        match self {
            PlacementProfiles::List(l) => l,
            PlacementProfiles::PerStep(_) => &[],
        }
    }

    /// The list a compiled Step runs on. Inlining resolves every map, so a
    /// map here means a Step was not compiled; the caller refuses it rather
    /// than run the Step on no profile.
    pub fn compiled(&self) -> Result<&[String], String> {
        match self {
            PlacementProfiles::List(l) => Ok(l),
            PlacementProfiles::PerStep(_) => Err(
                "`placement_profiles` is still a map from step id, which only an invoke step \
                 may hold before it is inlined"
                    .to_string(),
            ),
        }
    }

    /// Every profile name written, in either form.
    pub fn names(&self) -> impl Iterator<Item = &String> {
        let (list, map) = match self {
            PlacementProfiles::List(l) => (Some(l), None),
            PlacementProfiles::PerStep(m) => (None, Some(m)),
        };
        list.into_iter()
            .flatten()
            .chain(map.into_iter().flat_map(|m| m.values().flatten()))
    }

    /// The profiles an invoke step gives the library Step `lib_step` (its
    /// id in the library, or a nested invoke's inlined `<id>/…`): the whole
    /// list, or the map's entry for the Step's id in the library.
    pub(crate) fn for_library_step(&self, lib_step: &str) -> &[String] {
        match self {
            PlacementProfiles::List(l) => l,
            PlacementProfiles::PerStep(m) => {
                // The id as the library writes it, first hit wins: the id
                // whole (a Step id may hold `[`); its first part, before a
                // nested invoke's `/` outside a matrix coordinate's `[…]`;
                // that part before its first `[`.
                let first = first_id_segment(lib_step);
                let bare = first.split('[').next().unwrap_or(first);
                [lib_step, first, bare]
                    .into_iter()
                    .find_map(|id| m.get(id))
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            }
        }
    }
}

impl PartialEq<Vec<String>> for PlacementProfiles {
    fn eq(&self, other: &Vec<String>) -> bool {
        matches!(self, PlacementProfiles::List(l) if l == other)
    }
}

impl PartialEq<Vec<&str>> for PlacementProfiles {
    fn eq(&self, other: &Vec<&str>) -> bool {
        matches!(self, PlacementProfiles::List(l) if l == other)
    }
}

impl Serialize for PlacementProfiles {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            PlacementProfiles::List(l) => l.serialize(serializer),
            PlacementProfiles::PerStep(m) => m.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for PlacementProfiles {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// Dispatched on the shape, so an error names what was wrong inside
        /// the list or the map.
        struct FormVisitor;
        impl<'de> serde::de::Visitor<'de> for FormVisitor {
            type Value = PlacementProfiles;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "a list of placement profile names, or (on an invoke step) a map from a \
                     library step id to such a list",
                )
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<PlacementProfiles, A::Error> {
                Vec::<String>::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
                    .map(PlacementProfiles::List)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<PlacementProfiles, A::Error> {
                // An empty map names nothing, as an empty list does, and is
                // read as one so it serializes back to the same value.
                BTreeMap::<String, Vec<String>>::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )
                .map(|m| {
                    if m.is_empty() {
                        PlacementProfiles::default()
                    } else {
                        PlacementProfiles::PerStep(m)
                    }
                })
            }
        }
        deserializer.deserialize_any(FormVisitor)
    }
}

/// A **PlacementProfile** (ADR-0055): an operator-owned, cluster-scoped named
/// bundle mapping a `name` → concrete Kubernetes placement (nodeSelector /
/// tolerations / runtimeClass / annotations — an *opaque overlay*). It lives in
/// Scarab operator config, **not** in a pipeline; a step references it *by name*
/// via [`StepSpec::placement_profiles`]. Kept here as the authoring-side shape so
/// the executor and config layers share one definition.
///
/// It is *where a step lands* — not an `Environment` (deploy governance) and not
/// a `Run` (a pipeline instance). One profile in the registry may be `default`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementProfile {
    /// The name a step references in `placement_profiles`.
    pub name: String,
    /// Marks the profile applied when a step names none. At most one per registry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    /// The concrete k8s placement this profile contributes — merged onto the Pod.
    /// An opaque JSON **Pod** fragment (`{"spec": {...}}`, not a bare pod-spec),
    /// so an admin can bake any static placement fact in without a Scarab schema
    /// change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k8s: Option<serde_json::Value>,
    /// The profile carries a registry credential (a ServiceAccount with a
    /// push role, an init container that logs in): the executor applies it
    /// only to a Step with `registry_auth` whose credential the launch
    /// resolved (a trusted library, not a fork). Named on any other Step it
    /// fails the launch; on a `registry_auth` Step that gets no credential
    /// it is left out. An author names profiles, so this, not a Policy, is
    /// what keeps a push credential off a Step that runs repository code.
    /// It cannot be the `default` profile. Absent: `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub registry_auth_only: bool,
}

/// A **RetentionProfile** (ADR-0065 s2, git-bug 82c5775): an operator-owned,
/// cluster-scoped named bundle of per-class retention TTLs. The exact
/// [`PlacementProfile`] pattern: it lives in Scarab operator config
/// (`SCARAB_RETENTION_CONFIG_FILE`), **not** in a pipeline; a Pipeline may
/// *name* one via the top-level `retention_profile:` key but never defines
/// values — where the infrastructure is expensive, the system pays, not the author
/// (ADR-0061's governing principle).
///
/// **TTL-only** (2026-08-26 narrowing of ADR-0065's bundle): the warm space
/// budget, Cache-eligible directories and drop-and-re-derive thresholds are
/// deliberately NOT parsed — nothing consumes them yet, and an inert knob is
/// a silent lie. Each TTL is optional: an absent field falls back to the
/// operator's flat env default for that class (`SCARAB_RETENTION_*_DAYS`).
/// `pack_ttl_days` and `workspace_ttl_days` drive committed-fence expiry and
/// its reachability floor today; `log_ttl_days`/`artifact_ttl_days` are the
/// same classes the retention sweeper prunes, adopted there in a follow-up.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionProfile {
    /// The name a pipeline references in `retention_profile:`.
    pub name: String,
    /// Marks the profile applied when a run names none. At most one per registry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    /// How long a terminal run's Depot packs are kept, in days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_ttl_days: Option<u32>,
    /// How long a terminal run's logs are kept, in days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_ttl_days: Option<u32>,
    /// How long a terminal run's artifacts are kept, in days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_ttl_days: Option<u32>,
    /// How long a terminal run's workspace CAS stays reachable, in days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_ttl_days: Option<u32>,
}

/// What every operator profile registry entry answers — the shared machinery
/// ADR-0065 called for once a second profile type existed: lookup by name,
/// the at-most-one `default`, and registry validation live HERE rather than
/// being copy-pasted per profile kind.
pub trait NamedProfile {
    /// The name a pipeline/step references.
    fn profile_name(&self) -> &str;
    /// Whether this entry is the registry's default.
    fn is_default(&self) -> bool;
}

impl NamedProfile for PlacementProfile {
    fn profile_name(&self) -> &str {
        &self.name
    }
    fn is_default(&self) -> bool {
        self.default
    }
}

impl NamedProfile for RetentionProfile {
    fn profile_name(&self) -> &str {
        &self.name
    }
    fn is_default(&self) -> bool {
        self.default
    }
}

/// Look one profile up by name.
pub fn profile_named<'a, P: NamedProfile>(registry: &'a [P], name: &str) -> Option<&'a P> {
    registry.iter().find(|p| p.profile_name() == name)
}

/// The registry's `default`-flagged profile, if any.
pub fn default_profile<P: NamedProfile>(registry: &[P]) -> Option<&P> {
    registry.iter().find(|p| p.is_default())
}

/// Validate an operator profile registry: non-empty, unique names and at most
/// one `default`. `kind` names the registry in the message (a boot-failure
/// message must say WHICH gitops file to fix).
pub fn validate_profile_registry<P: NamedProfile>(
    registry: &[P],
    kind: &str,
) -> Result<(), String> {
    let mut names = BTreeSet::new();
    let mut defaults = 0usize;
    for p in registry {
        if p.profile_name().trim().is_empty() {
            return Err(format!("{kind} registry contains an empty profile name"));
        }
        if !names.insert(p.profile_name()) {
            return Err(format!(
                "{kind} registry names `{}` more than once",
                p.profile_name()
            ));
        }
        if p.is_default() {
            defaults += 1;
        }
    }
    if defaults > 1 {
        return Err(format!(
            "{kind} registry marks {defaults} profiles as `default` — at most one"
        ));
    }
    Ok(())
}

/// The ceiling on a step's `timeout:`, in seconds — 23 hours (ticket 16a7768
/// item 3).
///
/// Not arbitrary: the workspace token a step Pod's drain authenticates with
/// expires at `min(timeout + grace, 24h)`
/// (`scarab_executor_k8s::workspace_token::expiry_for`; a compile-time assert
/// there ties the numbers). A timeout past the ceiling would let a step
/// **outlive its own drain credential**: the drain 401s, exits transient, and
/// the attempt loops without ever publishing — 24 hours into the run.
/// Validation refuses it here, where the author is still looking. The hour of
/// slack above 23h keeps the token's full post-timeout grace un-truncated.
pub const MAX_STEP_TIMEOUT_SECS: u32 = 23 * 60 * 60;

/// Compute resources for a step (ADR-0055). Exact `cpu`/`memory`, not named
/// `size` tiers.
///
/// Each axis (CPU, memory) is a request and an optional limit (GH 286). The
/// request is what the scheduler reserves; the limit is the most the
/// container may use, and is the request when it is not set. A limit needs
/// its request and may not be below it or zero ([`Resources::problems`]).
///
/// An axis belongs to whoever mentions it: a step that sets either field of
/// an axis keeps that axis whole, and an axis it leaves alone is taken whole
/// from the fallback ([`Resources::or_defaults`]). Mixing one source's
/// request with another's limit could give a limit below the request, which
/// Kubernetes refuses.
///
/// The limit fields are left out of the serialized form when unset, so a
/// spec without limits stores the same bytes as before they existed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    /// CPU request, in millicpu.
    pub cpu_millis: Option<u32>,
    /// Memory request, in MiB.
    pub memory_mib: Option<u32>,
    /// CPU limit, in millicpu. Unset: the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_limit_millis: Option<u32>,
    /// Memory limit, in MiB. Unset: the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit_mib: Option<u32>,
}

impl Resources {
    /// Whether any field is set.
    pub fn is_declared(&self) -> bool {
        self.mentions_cpu() || self.mentions_memory()
    }

    fn mentions_cpu(&self) -> bool {
        self.cpu_millis.is_some() || self.cpu_limit_millis.is_some()
    }

    fn mentions_memory(&self) -> bool {
        self.memory_mib.is_some() || self.memory_limit_mib.is_some()
    }

    /// Why these resources cannot be applied, one sentence per problem;
    /// empty when they can.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (limit_field, limit, request_field, request) in [
            (
                "cpu_limit_millis",
                self.cpu_limit_millis,
                "cpu_millis",
                self.cpu_millis,
            ),
            (
                "memory_limit_mib",
                self.memory_limit_mib,
                "memory_mib",
                self.memory_mib,
            ),
        ] {
            let Some(limit) = limit else { continue };
            match request {
                _ if limit == 0 => out.push(format!("`{limit_field}` must be greater than zero")),
                None => out.push(format!(
                    "`{limit_field}` is set without `{request_field}`; set the request too"
                )),
                Some(request) if limit < request => out.push(format!(
                    "`{limit_field}` ({limit}) is below `{request_field}` ({request})"
                )),
                Some(_) => {}
            }
        }
        out
    }

    /// These resources with each axis they do not mention taken from
    /// `defaults`, request and limit together.
    pub fn or_defaults(&self, defaults: &Resources) -> Resources {
        let (cpu_millis, cpu_limit_millis) = if self.mentions_cpu() {
            (self.cpu_millis, self.cpu_limit_millis)
        } else {
            (defaults.cpu_millis, defaults.cpu_limit_millis)
        };
        let (memory_mib, memory_limit_mib) = if self.mentions_memory() {
            (self.memory_mib, self.memory_limit_mib)
        } else {
            (defaults.memory_mib, defaults.memory_limit_mib)
        };
        Resources {
            cpu_millis,
            memory_mib,
            cpu_limit_millis,
            memory_limit_mib,
        }
    }

    /// The CPU limit to apply: the limit, or the request when no limit is set.
    pub fn cpu_limit_or_request(&self) -> Option<u32> {
        self.cpu_limit_millis.or(self.cpu_millis)
    }

    /// The memory limit to apply: the limit, or the request when no limit is set.
    pub fn memory_limit_or_request(&self) -> Option<u32> {
        self.memory_limit_mib.or(self.memory_mib)
    }
}

/// `id` up to its first `/` outside a matrix leg's `[…]`: the outermost
/// part of an inlined Step's id (`inner[k=a/b]` of `inner[k=a/b]/build`).
fn first_id_segment(id: &str) -> &str {
    let mut depth = 0usize;
    for (i, c) in id.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            '/' if depth == 0 => return &id[..i],
            _ => {}
        }
    }
    id
}
