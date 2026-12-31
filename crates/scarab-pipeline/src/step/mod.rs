//! A step in the IR: [`StepSpec`] and the blocks it carries (security,
//! services, secrets, cache, retry, matrix, gates), and the placement and
//! retention profiles a step names.

mod credentials;
mod failure;
mod gate;
mod matrix;
mod permissions;
mod profiles;
mod resources;
mod security;
mod services;

pub use credentials::{
    cloud_identity_credential_server_url, cloud_identity_credentials_file,
    cloud_identity_token_env, cloud_identity_token_file, is_cloud_identity_name,
    is_cloud_identity_target_name, is_env_var_name, is_secret_file_name, ForgeToken, IdentityRef,
    RegistryAuth, SecretInputRef, SecretRef, CLOUD_IDENTITY_CREDENTIAL_SERVER_PORT,
    CLOUD_IDENTITY_DIR, CLOUD_IDENTITY_ENV_PREFIX, CLOUD_IDENTITY_SERVER_TOKEN_FILE,
    FORGE_TOKEN_FILE, FORGE_USERNAME_FILE, MAX_CLOUD_IDENTITY_NAME_CHARS, MAX_STEP_IDENTITIES,
    RESERVED_SECRET_FILES, SECRETS_DIR,
};
pub use failure::{
    is_check_lane_name, AllowFailure, ExitCodes, Retry, RetryOn, CHECK_LANE_NAME_MAX,
    MAX_ALLOWED_EXIT_CODE, MAX_ANY_EXIT_CODE, MAX_CHECK_LANES,
};
pub(crate) use gate::{is_connection_name, sha256_hex};
pub use gate::{
    ConnectionChoice, Gate, OriginEntry, OriginKind, PluginGateDef, PluginGateSpec,
    FORK_RUN_APPROVAL_GATE_KIND, MAX_PLUGIN_GATE_EXPIRES_AFTER_SECS,
};
pub(crate) use matrix::CoordinatePlacement;
pub use matrix::{Matrix, MatrixDimension};
pub use permissions::{
    library_identity_env, GrantPermission, LibraryPermissions, LibraryRequest, NamedPermission,
    PermissionKey, PermissionKind, LIBRARY_IDENTITY_ENV_PREFIX,
};
pub use profiles::{
    default_profile, profile_named, validate_profile_registry, NamedProfile, PlacementProfile,
    PlacementProfiles, ProfileOnlyFor, RetentionProfile,
};
pub use resources::{Resources, MAX_STEP_TIMEOUT_SECS};
pub use security::{Sandbox, StepSecurity};
pub(crate) use services::validate_service_uid;
pub use services::{HttpReady, ReadyProbe, ServiceSpec, SharedServiceSpec};

use crate::cel;
use crate::scope::{Guard, Scope};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
    /// installed in the org) or `plugin:<installation>/<gate>` (a plugin
    /// gate). Written as that string or as a map naming one kind, where a
    /// plugin gate may also choose its `connections:` (ADR 0097 §2; see
    /// [`Invoke`]). The step launches nothing itself; [`compile_with_libraries`]
    /// flattens the library's steps into the caller's DAG, id-namespaced by
    /// this step's id (`deploy/build`), with `needs` rewritten across the
    /// seam. After compile this field is always `None` (like `matrix`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoke: Option<Invoke>,
    /// Inputs supplied to an invoked library (ADR-0038), `name → value`. Only
    /// meaningful on an [`invoke`](StepSpec::invoke) step. Validated at compile
    /// against the library's [`Interface::inputs`](crate::params::Interface::inputs) (every required input present,
    /// no unknown extras), then injected into every inlined step as a
    /// `SCARAB_PARAM_<NAME>` env var (ADR-0008's param convention). Consumed by
    /// inlining — no compiled step retains it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub with: BTreeMap<String, String>,
    /// On an [`invoke`](StepSpec::invoke) step of the Pipeline file: which
    /// target each cloud identity of the library is used with (ADR 0105), by
    /// the name of the entry in the library's `cloud_identities`. A value is
    /// text, or `${{ matrix.<dim> }}` of the invoke step's own matrix. The org
    /// chooses the identity and the Pipeline its target, so a library names
    /// none. Consumed by inlining, onto
    /// [`LibraryRequest::target`]: no compiled step retains it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub targets: BTreeMap<String, String>,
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
    /// The secret inputs this Step gets (ADR 0108), written under `secrets:`
    /// as `{ input: … }` and moved here by the compiler, so that nothing that
    /// reads stored secrets takes one for a stored secret. An authored one is
    /// a compile error.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_inputs: Vec<SecretInputRef>,
    /// The cloud identities this Step asks for by name (ADR-0090), each
    /// resolved like a secret against the Run's org, Project and
    /// Environment. Run creation refuses a name that resolves to nothing. In
    /// an Environment-governed Run an identity is the Environment's
    /// authority; in a Run with no Environment the Step gets one only when
    /// the Run builds the repository's own code. In a library file a Step
    /// names entries of the library's `cloud_identities` instead, and the
    /// compiler writes the identities the org chose for them here (ADR 0099
    /// §5); a chosen name that resolves to nothing refuses the Run only when
    /// the entry is required.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identities: Vec<IdentityRef>,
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
    /// The **Check lane** this Step counts toward: a verdict of the Run
    /// posted as its own commit status, `scarab/<pipeline>/<lane>`. Absent =
    /// the default lane, whose verdict is the Run's status. A failure of a
    /// Step in another lane, for any reason, fails that lane and not the
    /// Run. The name is checked by
    /// [`is_check_lane_name`](crate::is_check_lane_name). Not allowed on a
    /// gate, a `deploy: true` Step or an invoke step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_lane: Option<String>,
    /// Authoring-only fan-out modifier; `None` on every compiled step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matrix: Option<Matrix>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<When>,
    /// `skip_when` (ADR-0094): a CEL condition decided once, when the Step
    /// is reached, before it launches or opens a wait. True skips it
    /// (**Skipped by condition**) and the Steps after it. It reads what a
    /// gate's `approve_when` reads, and must read `outputs` or `run.steps`.
    /// Refused on a library `invoke:` and on a matrix Step that another
    /// Step needs. It reads the scope [`skip_when_scope`](crate::skip_when_scope)
    /// gives. A Pipeline that uses it is stored with
    /// [`IR_VERSION_SKIP_WHEN`](crate::IR_VERSION_SKIP_WHEN).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_when: Option<String>,
    /// The scope [`skip_when`](Self::skip_when) alone read in a Run stored
    /// before [`IR_VERSION_MATRIX_LISTS`](crate::IR_VERSION_MATRIX_LISTS),
    /// where a matrix need was the list of its legs there only (ADR-0094
    /// §3). Since then a Step's own [`scope`](Self::scope) holds the lists,
    /// and the compiler no longer writes this. Kept so such a stored Run
    /// still decodes, and its `skip_when` still reads the list
    /// ([`skip_when_scope`](crate::skip_when_scope)). Refused in a Pipeline
    /// file.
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
    /// Of the cloud identities this Step asks for, the ones an org admin
    /// marked usable before approval (ADR 0107), by name: a Step that uses
    /// nothing else of the Environment's authority waits for no approval.
    /// Decided when the Run is created and stored with it; each launch and each
    /// refresh checks the identity itself again. Written only by Run creation,
    /// like [`environment_approval_gate`](Self::environment_approval_gate): an
    /// authored one is a compile error.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identities_before_approval: Vec<String>,
    /// The entries of its library's `permissions:` this Step uses and Run
    /// creation decides on (ADR 0099 §5, §6). Written only by the compiler
    /// and Run creation: an authored one is a compile error. Empty on a Step
    /// of the Pipeline file and of a library with no list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub library_requests: Vec<LibraryRequest>,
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
    pub(crate) fn is_invoke(&self) -> bool {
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
    pub(crate) fn is_from_installed_library(&self) -> bool {
        self.origin
            .last()
            .is_some_and(|link| link.kind == OriginKind::Library)
    }
}

pub(crate) fn is_false(b: &bool) -> bool {
    !*b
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

/// The upstream steps this step depends on (its DAG edges).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Needs(pub Vec<String>);

/// The input a matrix dimension or a `registry_auth` written as text reads:
/// `name` when the text is exactly one `${{ inputs.<name> }}` and nothing else.
pub(crate) fn exact_input_name(text: &str) -> Option<String> {
    exact_member(text, "inputs")
}

/// The matrix dimension a cloud identity target written as text reads: `dim`
/// when the text is exactly one `${{ matrix.<dim> }}` and nothing else.
pub(crate) fn exact_matrix_dimension(text: &str) -> Option<String> {
    exact_member(text, "matrix")
}

/// `name` when `text` is exactly one `${{ <root>.<name> }}` and nothing else.
fn exact_member(text: &str, root: &str) -> Option<String> {
    let (found, unterminated) = cel::scan_interpolations(text);
    match (found.as_slice(), unterminated) {
        ([only], None) if only.outer == (0..text.len()) => {
            match cel::path(text[only.inner.clone()].trim())?.as_slice() {
                [var, name] if var == root => Some(name.clone()),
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

/// A Step's `invoke:` as written (ADR-0038, ADR 0097 §2): the short string
/// (`plugin:argocd-nonprod/wait-live`) or the map
/// (`{ plugin: argocd-nonprod/wait-live, connections: { argocd: qa } }`),
/// kept whole and serialized back unchanged. The compiler reads it; a
/// compiled IR never holds one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Invoke(serde_json::Value);

impl Invoke {
    /// The value as written.
    pub(crate) fn written(&self) -> &serde_json::Value {
        &self.0
    }
}
