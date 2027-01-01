//! The `run.create` PolicyCheckpoint's input (ADR-0075 §2): consulted once per
//! Run, after compiling and trigger matching, before any Step row exists.
//!
//! Library and plugin rules are written here (ADR-0076 §1): every Step and
//! gate carries its `origin`, the invoke chain it was inlined from.
//!
//! **List caps.** Each list is a [`Capped`] list, and the checker's static
//! cost bound multiplies by the caps. They are chosen so ADR-0075 §4's
//! example rule, `steps.exists(s, s.origin.exists(o, …))`, fits under
//! [`MAX_COST`](crate::check::MAX_COST): its bound is
//! `1 + MAX_STEPS × (3 + 18 × MAX_ORIGIN)` = 75,265. ADR-0075 §5's rule, a
//! Step using the Environment's authority with no manual gate upstream, costs
//! 85,505 with [`MAX_UPSTREAM_GATES`] at 32; at 64 it would be 167,425. A
//! choice rule over every plugin gate's chosen connections (ADR 0097 §4),
//! `gates.exists(g, has(g.connections) && g.connections.exists(c, c.slot ==
//! 'argocd' && !(c.connection in ['staging', 'dev'])))`, costs about 6,400
//! with [`MAX_CONNECTION_SLOTS`] at 16. A Run whose input does not fit the
//! caps cannot be checked, so the engine must refuse it.
//!
//! **String caps.** Every string is at most
//! [`MAX_STRING_LEN`](crate::schema::MAX_STRING_LEN) bytes, the dispatch
//! reason (a [`FreeText`]) at most
//! [`MAX_FREE_TEXT_LEN`](crate::schema::MAX_FREE_TEXT_LEN); [`input_value`]
//! refuses a Run with a longer one, as it refuses one over a list cap.

use crate::schema::{check_string_lengths, Capped, EmptyIfAbsent, FreeText, Schema, Timestamp};
use crate::{policy_enum, policy_struct};

pub const CHECKPOINT: &str = "run.create";
pub const SCHEMA_VERSION: u32 = 1;

/// The most Steps a Run may have, after invoke inlining and matrix expansion.
pub const MAX_STEPS: usize = 512;
/// The most gates a Run may have.
pub const MAX_GATES: usize = 32;
/// The longest invoke chain: `scarab-pipeline` rejects nesting deeper than
/// its `MAX_INVOKE_DEPTH`, so a chain has at most that many targets.
pub const MAX_ORIGIN: usize = scarab_pipeline::MAX_INVOKE_DEPTH;
/// The most gates upstream of one Step, counted transitively.
pub const MAX_UPSTREAM_GATES: usize = MAX_GATES;
/// The most capability grants one Step may request.
pub const MAX_GRANTS: usize = 16;
/// The most secrets one Step may declare.
pub const MAX_SECRETS: usize = 32;
/// The most cloud identities one Step may ask for: the Pipeline's cap.
pub const MAX_IDENTITIES: usize = scarab_pipeline::MAX_STEP_IDENTITIES;
/// The most placement profiles one Step may name.
pub const MAX_PLACEMENT_PROFILES: usize = 8;
/// The most sidecar services one Step may have. A rule over every Step's
/// sidecars, `steps.exists(s, has(s.services) && s.services.exists(v,
/// 'run-as-root' in v.grants))`, costs about 512 × 80 under these caps.
pub const MAX_SIDECAR_SERVICES: usize = 8;
/// The most shared services a Run may have.
pub const MAX_SHARED_SERVICES: usize = 32;
/// The most grants one service may request: today only `run-as-root`.
pub const MAX_SERVICE_GRANTS: usize = 4;
/// The most connection slots a plugin gate has: a plugin manifest's cap
/// (`scarab_plugin::MAX_CONNECTION_SLOTS`, which the server checks is the
/// same).
pub const MAX_CONNECTION_SLOTS: usize = 16;
/// The most file inputs a Run may have: the Pipeline's cap.
pub const MAX_FILE_INPUTS: usize = scarab_pipeline::MAX_FILE_INPUTS;
/// The most secret inputs a Run may have: the Pipeline's cap.
pub const MAX_SECRET_INPUTS: usize = scarab_pipeline::MAX_SECRET_INPUTS;

policy_enum! {
    /// What started the Run (`scarab_forge::TriggerKind`).
    pub enum TriggerKind {
        Push => "push",
        PullRequest => "pull_request",
        Tag => "tag",
        Release => "release",
        Comment => "comment",
        Cron => "cron",
        Manual => "manual",
        Api => "api",
        Upstream => "upstream",
    }
}

policy_enum! {
    /// The kind of one link in an invoke chain (ADR-0076), or of the gate
    /// an Environment (`environment`) or Fork Run approval
    /// (`fork_run_approval_gate`) added to the Run.
    pub enum OriginKind {
        File => "file",
        Library => "library",
        Plugin => "plugin",
        Environment => "environment",
        ForkRunApprovalGate => "fork_run_approval_gate",
    }
}

policy_enum! {
    pub enum GateKind {
        Manual => "manual",
        Timer => "timer",
        External => "external",
        Plugin => "plugin",
    }
}

policy_enum! {
    /// The forge token a Step asks for (ADR-0076 §9).
    pub enum ForgeToken {
        Read => "read",
        Write => "write",
    }
}

policy_struct! {
    pub struct Org {
        pub name: String,
    }
}

policy_struct! {
    pub struct Project {
        pub name: String,
    }
}

policy_struct! {
    pub struct Trigger {
        pub kind: TriggerKind,
        /// The symbolic ref (`refs/heads/main`); a cron or API trigger may
        /// have none.
        pub r#ref: Option<String>,
        pub sha: Option<String>,
        /// A pull request from a fork.
        pub fork: bool,
        /// The forge account that caused the event.
        pub actor: Option<String>,
        /// The handle of the Principal whose linked forge identity is
        /// `actor`, when there is one.
        pub principal: Option<String>,
        /// That Principal's id. Absent from inputs recorded before it
        /// existed.
        pub principal_id: Option<String>,
        /// The reason given for a manual or API dispatch.
        pub reason: Option<FreeText>,
    }
}

policy_struct! {
    pub struct Pipeline {
        pub name: String,
        /// Absent when the Pipeline names no Environment.
        pub environment: Option<String>,
        pub deploy: bool,
    }
}

policy_struct! {
    /// One link of an invoke chain, outermost first.
    pub struct Origin {
        pub kind: OriginKind,
        pub name: String,
        /// Where an installed library comes from; only `library` links have one.
        pub source: Option<String>,
        pub content_hash: String,
    }
}

policy_struct! {
    pub struct UpstreamGate {
        pub id: String,
        pub kind: GateKind,
    }
}

policy_struct! {
    /// A sidecar service of a Step (the Step's `services:`): a container
    /// in the Step's Pod.
    pub struct SidecarService {
        /// Its position in the Step's `services` list, from 0.
        pub index: u64,
        pub image: String,
        /// The digest the image is pinned to (after `@`), if any.
        pub digest: Option<String>,
        /// `run-as-root` when the service runs as uid 0, the same name a
        /// Step's `grants` uses.
        pub grants: Capped<String, MAX_SERVICE_GRANTS>,
        /// The service runs as uid 0: it sets `run_as_root: true` or
        /// `run_as_user: 0`.
        pub run_as_root: bool,
        /// The uid the service names (`run_as_user`). Absent when it names
        /// none.
        pub run_as_user: Option<u64>,
    }
}

policy_struct! {
    /// A shared service of the Run (the Pipeline's `services:`): a Pod of
    /// its own that Steps reach with `uses:`.
    pub struct SharedService {
        /// The name Steps give in `uses:`.
        pub name: String,
        pub image: String,
        /// The digest the image is pinned to (after `@`), if any.
        pub digest: Option<String>,
        /// `run-as-root` when the service runs as uid 0, the same name a
        /// Step's `grants` uses.
        pub grants: Capped<String, MAX_SERVICE_GRANTS>,
        /// The service runs as uid 0: it sets `run_as_root: true` or
        /// `run_as_user: 0`.
        pub run_as_root: bool,
        /// The uid the service names (`run_as_user`). Absent when it names
        /// none.
        pub run_as_user: Option<u64>,
    }
}

policy_struct! {
    /// A Step's static `step.admit` input, with what `run.create` adds.
    pub struct Step {
        pub id: String,
        pub image: String,
        pub digest: Option<String>,
        /// What the Step's Pod asks for above the baseline: `run-as-root`
        /// when the Step or one of its sidecar `services` runs as uid 0,
        /// `privileged`, and `add-capabilities:<CAP>` for each capability.
        pub grants: Capped<String, MAX_GRANTS>,
        pub k8s_overlay: bool,
        pub secrets: Capped<String, MAX_SECRETS>,
        /// The names in `secrets` whose entry has `env: true`: each is an
        /// environment variable of the Step as well as a file. Absent from
        /// inputs recorded before it existed, so a rule reads it as
        /// `has(step.env_secrets) && 'NAME' in step.env_secrets`.
        pub env_secrets: Option<Capped<String, MAX_SECRETS>>,
        /// The Run's secret inputs the Step names in `secrets:`, by input name.
        /// Absent from inputs recorded before it existed, so a rule reads it
        /// as `has(step.secret_inputs) && 'NAME' in step.secret_inputs`.
        pub secret_inputs: Option<Capped<String, MAX_SECRET_INPUTS>>,
        /// The cloud identities the Step asks for by name (`identities:`).
        /// Absent from inputs recorded before it existed, so a rule reads it
        /// as `has(step.identities) && 'NAME' in step.identities`.
        pub identities: Option<Capped<String, MAX_IDENTITIES>>,
        /// The target of each cloud identity the Step names one for, as
        /// `<identity>/<target>`, such as `ecr-push/data`. Absent from inputs
        /// recorded before it existed, so a rule reads it as
        /// `has(step.identity_targets) && 'NAME/TARGET' in step.identity_targets`.
        pub identity_targets: Option<Capped<String, MAX_IDENTITIES>>,
        /// Which of `identities` the Step may have before anyone approves the
        /// Run, as an org admin marked them. Absent from inputs recorded
        /// before it existed, so a rule reads it as
        /// `has(step.identities_before_approval) && 'NAME' in step.identities_before_approval`.
        pub identities_before_approval: Option<Capped<String, MAX_IDENTITIES>>,
        pub placement_profiles: Capped<String, MAX_PLACEMENT_PROFILES>,
        pub deploy: bool,
        pub forge_token: Option<ForgeToken>,
        /// The sandbox the Step asks for (`security.sandbox`), e.g.
        /// `rootless-buildkit`. Absent when it asks for none, and from
        /// inputs recorded before it existed.
        pub sandbox: Option<String>,
        /// The Step asks for the Run's registry credential
        /// (`registry_auth: true`). Absent from inputs recorded before it
        /// existed, so a rule reads it as
        /// `has(step.registry_auth) && step.registry_auth`.
        pub registry_auth: Option<bool>,
        /// The uid the Step asks to run as (`security.run_as_user`). Absent
        /// when it names none, and from inputs recorded before it existed.
        /// `0` is also in `grants` as `run-as-root`, as `run_as_root: true`
        /// is.
        pub run_as_user: Option<u64>,
        /// The Step's sidecar services. Absent from inputs recorded before
        /// it existed, so a rule reads it as
        /// `has(step.services) && step.services.exists(v, v.run_as_root)`.
        pub services: Option<Capped<SidecarService, MAX_SIDECAR_SERVICES>>,
        /// The Step uses the Environment's authority: it declares secrets,
        /// asks for a cloud identity, requests a governed grant or a raw
        /// overlay, is a deploy Step, or asks for `forge_token: write`.
        pub uses_environment_authority: bool,
        /// Empty for a Step written in the Pipeline file itself.
        pub origin: Capped<Origin, MAX_ORIGIN>,
        pub upstream_gates: Capped<UpstreamGate, MAX_UPSTREAM_GATES>,
        /// The Step is guarded off: its own `when:` (or, for a library
        /// Step, its guard) decides it does not run for this Run's Event,
        /// so it stays Skipped for the whole Run. Run creation does not
        /// check what running it needs. Absent from inputs recorded before
        /// it existed, so a rule reads it as
        /// `has(step.guarded_off) && step.guarded_off`.
        pub guarded_off: Option<bool>,
        /// The Step's `skip_when`, the condition that skips it
        /// when it is reached. Absent when it has none, and from inputs
        /// recorded before it existed, so a rule reads it as
        /// `has(step.skip_when)`. As long as an expression may be.
        pub skip_when: Option<FreeText>,
    }
}

policy_struct! {
    pub struct Gate {
        pub id: String,
        pub kind: GateKind,
        pub origin: Capped<Origin, MAX_ORIGIN>,
        /// The ids of the Steps that depend on this gate.
        pub dependents: Capped<String, MAX_STEPS>,
        /// The gate's `skip_when`: a skip resolves nothing, so it never
        /// passes through `gate.resolve`. Absent when it has none, and from
        /// inputs recorded before it existed, so a rule refusing it on a
        /// prod gate reads `has(g.skip_when)`.
        pub skip_when: Option<FreeText>,
        /// The gate is an Environment approval gate: the Environment's
        /// approvers release it, as Run creation marked it on the stored
        /// gate. Absent from inputs recorded before it existed, so a rule
        /// reads it as
        /// `has(g.environment_approval_gate) && g.environment_approval_gate`.
        pub environment_approval_gate: Option<bool>,
        /// The ids of the Steps upstream of the gate through `needs`,
        /// directly or through other Steps, that have a `skip_when`, in
        /// Pipeline order: a skip there skips the gate too, so a rule can
        /// refuse a skip placed on a Step in front of a prod gate. Absent
        /// from inputs recorded before it existed, so a rule reads it as
        /// `has(g.upstream_skip_when) && size(g.upstream_skip_when) > 0`.
        pub upstream_skip_when: Option<Capped<String, MAX_STEPS>>,
        /// A plugin gate's chosen connection in each slot its plugin
        /// declares, by slot (ADR 0097 §4): the name its Step named, or
        /// `default`. What the Pipeline chose, not what the plugin calls.
        /// Absent on other gates, and from inputs recorded before it
        /// existed, so a rule reads it as
        /// `has(g.connections) && g.connections.exists(c, …)`.
        pub connections: Option<Capped<GateConnection, MAX_CONNECTION_SLOTS>>,
        /// The Run's secret inputs a plugin gate passes to its plugin, by
        /// input name. Empty on other gates. Absent from inputs recorded
        /// before it existed, so a rule reads it as
        /// `has(g.secret_inputs) && 'NAME' in g.secret_inputs`.
        pub secret_inputs: Option<Capped<String, MAX_SECRET_INPUTS>>,
    }
}

policy_struct! {
    /// One connection slot of a plugin gate and the connection the Run chose
    /// for it (ADR 0097 §4).
    pub struct GateConnection {
        /// The slot in the plugin's manifest, e.g. `argocd`.
        pub slot: String,
        /// The chosen connection: the name the Step named, or `default`.
        pub connection: String,
    }
}

policy_struct! {
    /// A file the Run takes as a `type: file` input (ADR 0096 §1): the
    /// Upload the dispatch named, or the file of an earlier Run it reuses,
    /// checked before the Run's first row.
    pub struct FileInput {
        /// The input's name.
        pub name: String,
        /// Where the file lands in the Workspace: the input's declared
        /// `path:`, and the input's text in `when:` and templates.
        pub path: String,
        /// The name the uploader gave the file. Untrusted text.
        pub filename: FreeText,
        /// Its size in bytes.
        pub size: u64,
        /// Its sha256, lowercase hex.
        pub sha256: String,
        /// The id of the person who uploaded it. For a reused file, the
        /// person who uploaded it first, not the one who reused it.
        pub uploader: String,
        /// The id of the Run whose file this Run reuses; absent for a file
        /// uploaded for this Run, and from inputs recorded before reuse
        /// existed, so a rule reads it as `has(f.from_run)`.
        pub from_run: Option<String>,
    }
}

policy_struct! {
    /// A secret a person typed for a secret input (ADR 0108), without
    /// its value.
    pub struct SecretInput {
        /// The input's name.
        pub name: String,
        /// What people see in its place: a length, and for some values the
        /// last 4 characters.
        pub shown: String,
    }
}

policy_struct! {
    /// The root: each field is a CEL variable.
    pub struct RunCreateInput {
        pub org: Org,
        pub project: Project,
        pub trigger: Trigger,
        pub pipeline: Pipeline,
        pub steps: Capped<Step, MAX_STEPS>,
        pub gates: Capped<Gate, MAX_GATES>,
        /// The Run's shared services. Absent from inputs recorded before it
        /// existed, so a rule reads it as
        /// `services != null && services.exists(v, v.run_as_root)`.
        pub services: Option<Capped<SharedService, MAX_SHARED_SERVICES>>,
        /// The Run's file inputs (ADR 0096), empty for a Run with none. An
        /// input recorded before it existed reads it as an empty list, so a
        /// rule reads it with no guard:
        /// `file_inputs.exists(f, f.size > 1048576u)`.
        pub file_inputs: EmptyIfAbsent<FileInput, MAX_FILE_INPUTS>,
        /// The Run's secret inputs, empty for a Run with none and in an input
        /// recorded before it existed.
        pub secret_inputs: EmptyIfAbsent<SecretInput, MAX_SECRET_INPUTS>,
        /// The handle of the human or token creating the Run; absent for a
        /// webhook.
        pub principal: Option<String>,
        /// Its id. Absent from inputs recorded before it existed.
        pub principal_id: Option<String>,
        pub time: Timestamp,
    }
}

pub fn schema() -> Schema {
    Schema::for_root::<RunCreateInput>(CHECKPOINT, SCHEMA_VERSION)
}

impl Timestamp {
    /// `ms` unix milliseconds; `None` outside chrono's range.
    pub fn from_unix_millis(ms: i64) -> Option<Timestamp> {
        chrono::DateTime::from_timestamp_millis(ms).map(Timestamp)
    }
}

/// What a `run.create` consultation knows besides the compiled Pipeline.
#[derive(Clone, Debug)]
pub struct RunCreateFacts {
    pub org: String,
    pub project: String,
    pub trigger: Trigger,
    /// The Pipeline file, e.g. `.scarab/deploy.yaml`: the Pipeline's name
    /// when it declares none.
    pub pipeline_path: String,
    /// The Environment the Run is governed by, when its Pipeline names one.
    pub environment: Option<String>,
    /// The handle of the human or token creating the Run; `None` for a
    /// webhook.
    pub principal: Option<String>,
    /// Its id (ADR-0080).
    pub principal_id: Option<String>,
    pub time: Timestamp,
    /// The Run's resolved launch parameters (empty for a webhook). Not part
    /// of the input: each Step's `image` is previewed with them, the image
    /// as Run creation knows it (ADR-0076).
    pub params: std::collections::BTreeMap<String, serde_json::Value>,
    /// The Run's checked `event` values (ADR-0076 §9). Not part of the
    /// input either: an image is previewed with them, as with `params`.
    pub event: serde_json::Map<String, serde_json::Value>,
    /// The Steps the Run leaves out by their `when:` (ADR 0093): each is
    /// listed, marked `guarded_off`.
    pub guarded_off: scarab_pipeline::GuardedOff,
    /// The Run's file inputs, checked before its first row (ADR 0096 §3).
    /// Empty for a Run with none, and for a Policy dry run.
    pub files: Vec<FileInput>,
    /// The Run's secret inputs. Empty for a Run with none, and for a Policy
    /// dry run.
    pub secrets: Vec<SecretInput>,
    /// Each plugin gate's chosen connection in each slot, by gate id, then
    /// slot, as Run creation decided it (ADR 0097 §4). A gate that is not
    /// here has no `connections` in the input.
    pub gate_connections:
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
}

/// A Run whose Steps or gates do not fit a list cap of the input schema. Its
/// input cannot be checked, so the engine refuses the Run when a Policy
/// applies (ADR-0075 §2); the message names the cap.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CapExceeded(pub String);

/// `items` as a capped list, or the refusal naming `owner`, the list's `noun`
/// and the cap.
pub fn capped<T, const N: usize>(
    items: Vec<T>,
    owner: &dyn Fn() -> String,
    noun: &str,
) -> Result<Capped<T, N>, CapExceeded> {
    let len = items.len();
    Capped::new(items).ok_or_else(|| cap_message(owner, len, noun, N))
}

/// Each cloud identity `step` names a target for, as `<identity>/<target>`.
pub fn identity_targets(
    step: &scarab_pipeline::StepSpec,
    owner: &dyn Fn() -> String,
) -> Result<Capped<String, MAX_IDENTITIES>, CapExceeded> {
    let targets = step
        .identity_targets()
        .into_iter()
        .map(|(identity, target)| format!("{identity}/{target}"))
        .collect();
    capped(targets, owner, "cloud identity targets")
}

/// The secret inputs `step`, or a plugin gate, names, each once.
pub fn secret_inputs(
    step: &scarab_pipeline::StepSpec,
    owner: &dyn Fn() -> String,
) -> Result<Capped<String, MAX_SECRET_INPUTS>, CapExceeded> {
    let names: std::collections::BTreeSet<&str> = step
        .secret_inputs
        .iter()
        .map(|s| s.input.as_str())
        .collect();
    let names = names.into_iter().map(str::to_string).collect();
    capped(names, owner, "secret inputs")
}

/// `identities_before_approval` of `step`, whose words are `owner`.
pub fn identities_before_approval(
    step: &scarab_pipeline::StepSpec,
    owner: &dyn Fn() -> String,
) -> Result<Capped<String, MAX_IDENTITIES>, CapExceeded> {
    let names = step.identities_before_approval.clone();
    capped(names, owner, "cloud identities usable before approval")
}

fn cap_message(owner: &dyn Fn() -> String, len: usize, noun: &str, cap: usize) -> CapExceeded {
    CapExceeded(format!(
        "{} has {len} {noun}, more than the {cap} a run.create Policy can check, so the Run \
         is refused",
        owner()
    ))
}

pub fn origin_of(
    chain: &[scarab_pipeline::OriginEntry],
    owner: &dyn Fn() -> String,
) -> Result<Capped<Origin, MAX_ORIGIN>, CapExceeded> {
    let links = chain
        .iter()
        .map(|o| Origin {
            kind: match o.kind {
                scarab_pipeline::OriginKind::File => OriginKind::File,
                scarab_pipeline::OriginKind::Library => OriginKind::Library,
                scarab_pipeline::OriginKind::Plugin => OriginKind::Plugin,
                scarab_pipeline::OriginKind::Environment => OriginKind::Environment,
                scarab_pipeline::OriginKind::ForkRunApprovalGate => OriginKind::ForkRunApprovalGate,
            },
            name: o.name.clone(),
            source: o.source.clone(),
            content_hash: o.content_hash.clone(),
        })
        .collect();
    capped(links, owner, "links in its origin chain")
}

pub fn gate_kind(step: &scarab_pipeline::StepSpec) -> Result<GateKind, CapExceeded> {
    match step.gate_kind() {
        Some("manual") => Ok(GateKind::Manual),
        Some("timer") => Ok(GateKind::Timer),
        Some("external") => Ok(GateKind::External),
        Some("plugin") => Ok(GateKind::Plugin),
        other => Err(CapExceeded(format!(
            "gate `{}` has kind {other:?}, which a run.create Policy cannot check, so the Run is refused",
            step.id
        ))),
    }
}

/// What a Step uses of the Environment that governs its Run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvironmentUse {
    /// Nothing of its authority.
    Nothing,
    /// Its authority, but only cloud identities usable before approval (ADR
    /// 0107): the Run's ref must be allowed, and nobody has to approve.
    BeforeApproval,
    /// Its authority, which an approval must admit where the Environment has
    /// approvers.
    NeedsApproval,
}

/// What `step` uses of the Environment. It uses the Environment's authority
/// (ADR-0075 §5) when it declares stored secrets, asks for a cloud identity
/// (ADR-0090), requests a governed grant or a raw overlay, is a deploy Step
/// (itself, or every non-gate Step of a `deploy: true` Pipeline), or asks for
/// `forge_token: write` (ADR-0076 §9). One such use needs an approval, but for
/// a cloud identity Run creation listed in
/// [`identities_before_approval`](scarab_pipeline::StepSpec::identities_before_approval).
/// A secret input is no such use (ADR 0109): the person who starts the Run
/// brings it, with an Environment or without one.
pub fn environment_use(
    ir: &scarab_pipeline::PipelineIr,
    step: &scarab_pipeline::StepSpec,
) -> EnvironmentUse {
    if step.is_gate() {
        return EnvironmentUse::Nothing;
    }
    let governed_grant = step
        .security
        .as_ref()
        .is_some_and(|s| s.privileged || !s.add_capabilities.is_empty());
    let more_than_identities = !step.secrets.is_empty()
        || governed_grant
        || step.k8s_overlay.is_some()
        || step.deploy
        || ir.deploy
        || step.forge_token == Some(scarab_pipeline::ForgeToken::Write);
    let before_approval = |name: &String| step.identities_before_approval.contains(name);
    if more_than_identities || !step.identities.iter().all(|i| before_approval(&i.name)) {
        EnvironmentUse::NeedsApproval
    } else if step.identities.is_empty() {
        EnvironmentUse::Nothing
    } else {
        EnvironmentUse::BeforeApproval
    }
}

/// Whether `step` uses the Environment's authority at all, with an approval or
/// before one ([`environment_use`]): what a Policy reads.
pub fn uses_environment_authority(
    ir: &scarab_pipeline::PipelineIr,
    step: &scarab_pipeline::StepSpec,
) -> bool {
    environment_use(ir, step) != EnvironmentUse::Nothing
}

/// Whether `step` uses authority that an approval must admit where the
/// Environment has approvers ([`environment_use`]).
pub fn needs_environment_approval(
    ir: &scarab_pipeline::PipelineIr,
    step: &scarab_pipeline::StepSpec,
) -> bool {
    environment_use(ir, step) == EnvironmentUse::NeedsApproval
}

/// A gate of a Run whose origin includes a plugin link: what the closed
/// plugin default ([`plugins_closed_default`](crate::evaluate::plugins_closed_default))
/// checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginGate {
    pub gate: String,
    pub plugin: String,
}

/// Each (gate, plugin) pair of `ir`, in Pipeline order, read from the
/// compiled Pipeline itself: the plugin default holds whether or not the
/// Run's input could be built.
pub fn plugin_gates(ir: &scarab_pipeline::PipelineIr) -> Vec<PluginGate> {
    ir.steps
        .iter()
        .filter(|s| s.is_gate())
        .flat_map(|s| {
            s.origin
                .iter()
                .filter(|o| o.kind == scarab_pipeline::OriginKind::Plugin)
                .map(|o| PluginGate {
                    gate: s.id.clone(),
                    plugin: o.name.clone(),
                })
        })
        .collect()
}

/// Whether a gate of `ir` comes from a plugin: such a Run is consulted at
/// `run.create` even when no Policy is stored, for the closed plugin
/// default ([`plugins_closed_default`](crate::evaluate::plugins_closed_default)).
pub fn has_plugin_gate(ir: &scarab_pipeline::PipelineIr) -> bool {
    ir.steps.iter().any(|s| {
        s.is_gate()
            && s.origin
                .iter()
                .any(|o| o.kind == scarab_pipeline::OriginKind::Plugin)
    })
}

/// Refuses a Run over [`MAX_STEPS`] Steps or [`MAX_GATES`] gates, in time
/// linear in its size. [`input_from_pipeline`] checks this first, before any
/// work that grows faster than the Run: a Pipeline that compiles to 100,000
/// Steps is refused here.
pub fn check_run_caps(ir: &scarab_pipeline::PipelineIr) -> Result<(), CapExceeded> {
    let run = || "the Run".to_string();
    let gate_count = ir.steps.iter().filter(|s| s.is_gate()).count();
    let step_count = ir.steps.len() - gate_count;
    if step_count > MAX_STEPS {
        return Err(cap_message(&run, step_count, "Steps", MAX_STEPS));
    }
    if gate_count > MAX_GATES {
        return Err(cap_message(&run, gate_count, "gates", MAX_GATES));
    }
    Ok(())
}

/// Builds the `run.create` input of a compiled Pipeline (ADR-0075 §2). Every
/// Step is listed, including the guarded-off ones (a `when:` leaves them
/// out of the Run), each marked `guarded_off`: they are part of the file. Gates are listed under `gates`, every other Step under
/// `steps`. Upstream gates and a gate's dependents are transitive over
/// `needs`.
pub fn input_from_pipeline(
    ir: &scarab_pipeline::PipelineIr,
    facts: RunCreateFacts,
) -> Result<RunCreateInput, CapExceeded> {
    use std::collections::HashMap;

    check_run_caps(ir)?;
    let run = || "the Run".to_string();

    // Each Step's transitive upstream gates, as a bit set over the gates
    // (at most MAX_GATES, so one u64), in O(Steps × needs). Steps are
    // visited in dependency order (Kahn's algorithm over `needs`); the DAG is
    // validated, and a Step left on a cycle all the same gets no gates.
    let index: HashMap<&str, usize> = ir
        .steps
        .iter()
        .enumerate()
        .map(|(i, s)| (s.id.as_str(), i))
        .collect();
    let gate_bit: HashMap<usize, u64> = ir
        .steps
        .iter()
        .enumerate()
        .filter(|(_, s)| s.is_gate())
        .enumerate()
        .map(|(bit, (i, _))| (i, 1u64 << bit))
        .collect();
    let needs: Vec<Vec<usize>> = ir
        .steps
        .iter()
        .map(|s| {
            s.needs
                .0
                .iter()
                .filter_map(|n| index.get(n.as_str()).copied())
                .collect()
        })
        .collect();
    let mut waiting: Vec<usize> = needs.iter().map(Vec::len).collect();
    let mut needed_by: Vec<Vec<usize>> = vec![Vec::new(); ir.steps.len()];
    for (i, ns) in needs.iter().enumerate() {
        for &n in ns {
            needed_by[n].push(i);
        }
    }
    let mut upstream_gates_of = vec![0u64; ir.steps.len()];
    let mut ready: Vec<usize> = (0..ir.steps.len()).filter(|&i| waiting[i] == 0).collect();
    while let Some(i) = ready.pop() {
        upstream_gates_of[i] = needs[i].iter().fold(0, |acc, &n| {
            acc | upstream_gates_of[n] | gate_bit.get(&n).copied().unwrap_or(0)
        });
        for &d in &needed_by[i] {
            waiting[d] -= 1;
            if waiting[d] == 0 {
                ready.push(d);
            }
        }
    }

    // A gate's dependents, in Pipeline order: every non-gate Step with it
    // upstream.
    let mut dependents_of: HashMap<usize, Vec<String>> = HashMap::new();
    for (i, s) in ir.steps.iter().enumerate() {
        if s.is_gate() {
            continue;
        }
        for (&g, &bit) in &gate_bit {
            if upstream_gates_of[i] & bit != 0 {
                dependents_of.entry(g).or_default().push(s.id.clone());
            }
        }
    }
    // The gates in Pipeline order, for each Step's `upstream_gates`.
    let mut gate_order: Vec<(usize, u64)> = gate_bit.iter().map(|(&i, &b)| (i, b)).collect();
    gate_order.sort_unstable();

    let mut steps = Vec::new();
    let mut gates = Vec::new();
    for (i, s) in ir.steps.iter().enumerate() {
        let what = || format!("Step `{}`", s.id);
        let gate_what = || format!("gate `{}`", s.id);
        if s.is_gate() {
            gates.push(Gate {
                id: s.id.clone(),
                kind: gate_kind(s)?,
                origin: origin_of(&s.origin, &gate_what)?,
                dependents: capped(
                    dependents_of.remove(&i).unwrap_or_default(),
                    &gate_what,
                    "dependent Steps",
                )?,
                skip_when: s.skip_when.clone().map(FreeText),
                // The mark Run creation stores on the gate: only a Run an
                // Environment governs has one, and a Fork Run approval gate
                // is never one.
                environment_approval_gate: Some(
                    s.environment_approval_gate == Some(true)
                        && s.counts_as_environment_approval_gate(),
                ),
                upstream_skip_when: Some(capped(
                    upstream_skip_when(ir, &needs, i),
                    &gate_what,
                    "Steps upstream of it with a `skip_when`",
                )?),
                connections: facts
                    .gate_connections
                    .get(&s.id)
                    .map(|chosen| {
                        let chosen = chosen
                            .iter()
                            .map(|(slot, connection)| GateConnection {
                                slot: slot.clone(),
                                connection: connection.clone(),
                            })
                            .collect();
                        capped(chosen, &gate_what, "connection slots")
                    })
                    .transpose()?,
                secret_inputs: Some(secret_inputs(s, &gate_what)?),
            });
            continue;
        }
        let mut upstream_gates = Vec::new();
        for &(g, bit) in &gate_order {
            if upstream_gates_of[i] & bit != 0 {
                let g = &ir.steps[g];
                upstream_gates.push(UpstreamGate {
                    id: g.id.clone(),
                    kind: gate_kind(g)?,
                });
            }
        }
        let mut grants = Vec::new();
        // `run_as_user: 0` is the same request as `run_as_root: true`. A
        // sidecar service running as root puts a root container in the
        // Step's Pod, so a rule over `grants` sees it too.
        if s.security.as_ref().is_some_and(|x| x.runs_as_root())
            || s.services.iter().any(|v| v.runs_as_root())
        {
            grants.push("run-as-root".to_string());
        }
        if let Some(sec) = &s.security {
            if sec.privileged {
                grants.push("privileged".to_string());
            }
            grants.extend(
                sec.add_capabilities
                    .iter()
                    .map(|c| format!("add-capabilities:{c}")),
            );
        }
        // The image the Step will launch with, as far as Run creation knows
        // it: the same renderer as the launch, with only literal values
        // (ADR-0076). A `${{` left in it is not known yet, so it pins
        // nothing.
        let image = scarab_pipeline::preview_image(
            &s.image,
            s.scope.as_ref(),
            &s.matrix_values,
            &facts.params,
            &facts.event,
        );
        let digest = image_digest(&image);
        let sidecars = s
            .services
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let svc = || format!("sidecar service {i} of Step `{}`", s.id);
                Ok(SidecarService {
                    index: i as u64,
                    image: v.image.clone(),
                    digest: image_digest(&v.image),
                    grants: service_grants(v, &svc)?,
                    run_as_root: v.runs_as_root(),
                    run_as_user: v.run_as_user.map(u64::from),
                })
            })
            .collect::<Result<Vec<_>, CapExceeded>>()?;
        steps.push(Step {
            id: s.id.clone(),
            image,
            digest,
            grants: capped(grants, &what, "grants")?,
            k8s_overlay: s.k8s_overlay.is_some(),
            secrets: capped(
                s.secrets.iter().map(|x| x.name.clone()).collect(),
                &what,
                "secrets",
            )?,
            env_secrets: Some(capped(
                s.secrets
                    .iter()
                    .filter(|x| x.env)
                    .map(|x| x.name.clone())
                    .collect(),
                &what,
                "secrets",
            )?),
            secret_inputs: Some(secret_inputs(s, &what)?),
            identities: Some(capped(s.identity_names(), &what, "cloud identities")?),
            identity_targets: Some(identity_targets(s, &what)?),
            identities_before_approval: Some(identities_before_approval(s, &what)?),
            // A compiled Step holds a list; a map left by a Step that was not
            // inlined is refused, never read as no profile.
            placement_profiles: capped(
                s.placement_profiles
                    .compiled()
                    .map_err(|e| CapExceeded(format!("{}: {e}", what())))?
                    .to_vec(),
                &what,
                "placement profiles",
            )?,
            deploy: s.deploy || ir.deploy,
            forge_token: s.forge_token.map(|t| match t {
                scarab_pipeline::ForgeToken::Read => ForgeToken::Read,
                scarab_pipeline::ForgeToken::Write => ForgeToken::Write,
            }),
            sandbox: s.sandbox().map(|x| x.as_str().to_string()),
            registry_auth: Some(s.registry_auth.asks()),
            run_as_user: s
                .security
                .as_ref()
                .and_then(|x| x.run_as_user)
                .map(u64::from),
            services: Some(capped(sidecars, &what, "sidecar services")?),
            uses_environment_authority: uses_environment_authority(ir, s),
            origin: origin_of(&s.origin, &what)?,
            upstream_gates: capped(upstream_gates, &what, "gates upstream of it")?,
            guarded_off: Some(facts.guarded_off.contains(&s.id)),
            skip_when: s.skip_when.clone().map(FreeText),
        });
    }
    let shared = ir
        .services
        .iter()
        .map(|v| {
            let svc = || format!("shared service `{}`", v.name);
            Ok(SharedService {
                name: v.name.clone(),
                image: v.spec.image.clone(),
                digest: image_digest(&v.spec.image),
                grants: service_grants(&v.spec, &svc)?,
                run_as_root: v.spec.runs_as_root(),
                run_as_user: v.spec.run_as_user.map(u64::from),
            })
        })
        .collect::<Result<Vec<_>, CapExceeded>>()?;
    Ok(RunCreateInput {
        org: Org { name: facts.org },
        project: Project {
            name: facts.project,
        },
        trigger: facts.trigger,
        pipeline: Pipeline {
            name: ir.name.clone().unwrap_or(facts.pipeline_path),
            environment: facts.environment,
            deploy: ir.deploy,
        },
        steps: capped(steps, &run, "Steps")?,
        gates: capped(gates, &run, "gates")?,
        services: Some(capped(shared, &run, "shared services")?),
        file_inputs: EmptyIfAbsent(capped(facts.files, &run, "file inputs")?),
        secret_inputs: EmptyIfAbsent(capped(facts.secrets, &run, "secret inputs")?),
        principal: facts.principal,
        principal_id: facts.principal_id,
        time: facts.time,
    })
}

/// The digest `image` is pinned to (the part after `@`); none while it holds
/// a `${{` not known yet, which pins nothing.
fn image_digest(image: &str) -> Option<String> {
    (!image.contains("${{"))
        .then(|| image.rsplit_once('@').map(|(_, d)| d.to_string()))
        .flatten()
        .filter(|d| !d.is_empty())
}

/// A service's grants: `run-as-root` when it runs as uid 0 (`run_as_root:
/// true` or `run_as_user: 0`, [`ServiceSpec::runs_as_root`]).
///
/// [`ServiceSpec::runs_as_root`]: scarab_pipeline::ServiceSpec::runs_as_root
fn service_grants(
    svc: &scarab_pipeline::ServiceSpec,
    owner: &dyn Fn() -> String,
) -> Result<Capped<String, MAX_SERVICE_GRANTS>, CapExceeded> {
    let grants = if svc.runs_as_root() {
        vec!["run-as-root".to_string()]
    } else {
        Vec::new()
    };
    capped(grants, owner, "grants")
}

/// The ids of the Steps of `ir` upstream of Step `at` through `needs`
/// (`needs[i]` holds Step `i`'s, by index), directly or through other
/// Steps, that have a `skip_when`, in Pipeline order.
fn upstream_skip_when(
    ir: &scarab_pipeline::PipelineIr,
    needs: &[Vec<usize>],
    at: usize,
) -> Vec<String> {
    let mut seen = vec![false; ir.steps.len()];
    let mut stack: Vec<usize> = needs[at].clone();
    while let Some(i) = stack.pop() {
        if !std::mem::replace(&mut seen[i], true) {
            stack.extend(&needs[i]);
        }
    }
    ir.steps
        .iter()
        .zip(seen)
        .filter(|(s, up)| *up && s.skip_when.is_some())
        .map(|(s, _)| s.id.clone())
        .collect()
}

/// The `run.create` input of `ir` as a PolicyDecision records it: built by
/// [`input_from_pipeline`], then checked against the string caps (see the
/// module documentation). An `Err` names the list or the string that does
/// not fit.
pub fn input_value(
    ir: &scarab_pipeline::PipelineIr,
    facts: RunCreateFacts,
) -> Result<serde_json::Value, CapExceeded> {
    let input = input_from_pipeline(ir, facts)?;
    let value = serde_json::to_value(input).map_err(|e| CapExceeded(e.to_string()))?;
    check_string_lengths(&schema(), &value).map_err(|e| {
        CapExceeded(format!(
            "`{}` is {} bytes, more than the {} a run.create Policy can check, so the Run \
             is refused",
            e.path, e.len, e.max
        ))
    })?;
    Ok(value)
}
