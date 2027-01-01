//! Where a Run's Steps come from, as the Run page shows it (ADR-0076):
//!
//! - each Step's **origin**, the invoke chain the compiler recorded, with a
//!   mark on every library version yanked in the Run's org since;
//! - the Run's **yanked libraries**, so the page can say why a Rerun is
//!   refused before anyone clicks it;
//! - a plugin gate's **view**: who releases it, the connection it chose in
//!   each slot, when it expires, the inputs rendered when it was reached,
//!   and its typed outputs;
//! - `GET /v1/runs/{id}/steps/{step}/origin`: the chain, the inputs bound in
//!   the Step's invocation, and the Step's image, command and env rendered as
//!   its launch renders them.
//! - `GET /v1/runs/{id}/manifest`: the Pipeline file the Run was created
//!   from, as recorded at creation, and the libraries and plugin gates its
//!   Steps were inlined from.
//!
//! Everything is read from the stored IR, leniently: a field this release
//! does not know is ignored, so a Run created by a newer server still shows.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_engine::{RunId, StepId, StepRun};
use scarab_identity::Action;
use scarab_plugin::{InstallationState, StoredInstallation};

use crate::auth::authorize_scoped;
use crate::base::error::ApiError;
use crate::base::run_facts::run_scope;
use crate::state::AppState;

// ---------------------------------------------------------------------------
// The stored IR, as far as these views read it
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct Ir {
    #[serde(default)]
    steps: Vec<IrStep>,
    /// The Environment the Run names, if any.
    #[serde(default)]
    environment: Option<String>,
    /// The same IR read as the pipeline crate's type, which the approve
    /// handler reads too; `None` for an IR this release cannot read (a Run
    /// created by a newer server).
    #[serde(skip)]
    typed: Option<scarab_pipeline::PipelineIr>,
}

impl Ir {
    /// Whether `step` is an Environment approval gate, as the approve handler
    /// judges it: in a Run that names an Environment,
    /// [`scarab_pipeline::StepSpec::counts_as_environment_approval_gate`],
    /// which counts a `manual` gate of a Run created before the mark existed.
    /// Where the IR cannot be read as the pipeline type, the handler asks the
    /// approvers, so every `manual` gate counts here too.
    fn is_environment_approval_gate(&self, step: &IrStep) -> bool {
        if self.environment.is_none() {
            return false;
        }
        match &self.typed {
            Some(ir) => ir
                .steps
                .iter()
                .find(|s| s.id == step.id)
                .is_some_and(|s| s.counts_as_environment_approval_gate()),
            None => step.gate.as_ref().and_then(|g| g.kind()) == Some("manual"),
        }
    }
}

#[derive(Deserialize)]
struct IrStep {
    id: String,
    #[serde(default)]
    origin: Vec<IrOrigin>,
    #[serde(default)]
    plugin_gate: Option<IrPluginGate>,
    #[serde(default)]
    scope: Option<serde_json::Value>,
    /// The Step's `skip_when` (ADR-0094).
    #[serde(default)]
    skip_when: Option<String>,
    /// The gate with its settings, read from the keys a stored IR holds
    /// them in ([`scarab_pipeline::StoredGateKeys`]).
    #[serde(flatten, deserialize_with = "stored_gate")]
    gate: Option<scarab_pipeline::Gate>,
}

fn stored_gate<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<scarab_pipeline::Gate>, D::Error> {
    Ok(scarab_pipeline::StoredGateKeys::deserialize(d)?.gate())
}

#[derive(Deserialize, Clone)]
struct IrOrigin {
    kind: String,
    name: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    content_hash: String,
}

#[derive(Deserialize)]
struct IrPluginGate {
    installation: String,
    gate: String,
    #[serde(default)]
    outputs: Vec<IrOutput>,
}

#[derive(Deserialize)]
struct IrOutput {
    name: String,
    #[serde(default = "string_type")]
    r#type: String,
}

fn string_type() -> String {
    "string".into()
}

async fn read_ir(st: &AppState, run: &RunId) -> Result<Ir, ApiError> {
    use serde::Deserialize as _;
    let Some(raw) = st.db.run_ir(run).await? else {
        return Ok(Ir::default());
    };
    let mut ir = Ir::deserialize(&raw).unwrap_or_default();
    ir.typed = scarab_pipeline::PipelineIr::deserialize(&raw).ok();
    Ok(ir)
}

/// The Environment a Run names (`name`, from [`step_views`]), with its
/// display name when the org still has an Environment of that name. `None`
/// for a Run that names none.
pub(crate) async fn run_environment(
    st: &AppState,
    run: &RunId,
    name: Option<String>,
) -> Result<Option<RunEnvironmentDto>, ApiError> {
    let Some(name) = name else {
        return Ok(None);
    };
    let org = st.db.run_tenant(run).await?.map(|(org, _)| org);
    // A display name is for show: a store that cannot answer leaves it out.
    let display_name = match (org, st.environment_governance.as_ref()) {
        (Some(org), Some(store)) => store
            .org_environment(&org, &name)
            .await
            .ok()
            .flatten()
            .and_then(|e| e.display_name),
        _ => None,
    };
    Ok(Some(RunEnvironmentDto { name, display_name }))
}

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

/// The Environment a Run names.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RunEnvironmentDto {
    /// The name the pipeline's `environment:` uses.
    pub name: String,
    /// What headings show in its place; absent when it has none or the org
    /// no longer has an Environment of that name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// One link of a Step's invoke chain, outermost first.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct OriginLinkDto {
    /// `file`, `library`, `plugin`, or `environment` for the gate an
    /// Environment added to the Run.
    pub kind: String,
    /// A repo-relative path (`file`), the library name (`library`) or the
    /// plugin installation and gate (`plugin`).
    pub name: String,
    /// Where an installed library comes from, at its commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// SHA-256 of the library source (or of the plugin's approved manifest).
    pub content_hash: String,
    /// The version is yanked in the Run's org now.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub yanked: bool,
}

/// A library version a Run uses that is yanked in its org.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RunYankDto {
    /// The library name, as `invoke: lib:<name>` writes it.
    pub name: String,
    pub content_hash: String,
    pub reason: String,
    pub yanked_by: String,
    pub yanked_at: i64,
    /// The Steps of the Run inlined from it.
    pub steps: Vec<String>,
}

/// One output a plugin gate returns on release.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GateOutputDto {
    pub name: String,
    /// `string`, `boolean` or `number`.
    pub r#type: String,
    /// The value the plugin released the gate with; absent until then.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub value: Option<serde_json::Value>,
}

/// What a `gate: plugin` node waits on, and where its wait stands.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PluginGateViewDto {
    /// The Principal that may release it: `plugin:<installation>`.
    pub releaser: String,
    pub installation: String,
    /// The gate's name in the plugin's manifest.
    pub gate: String,
    /// The chosen connection in each connection slot of the installation,
    /// decided when the Run was created: the name the step gave, or
    /// `default` for a slot it named none for. A gate of a Run created
    /// before Runs chose connections shows `default` in each slot. When the
    /// installation is gone, what Run creation stored, if anything.
    pub connections: BTreeMap<String, String>,
    /// `enabled`, `killed`, or `unreadable` when this server cannot read the
    /// installation (a newer Scarab stored it), so its answer is not taken
    /// here; absent when the installation is gone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub killed_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub killed_at: Option<i64>,
    /// The gate's `gate.expires_after`, seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_after: Option<u64>,
    /// When the latest wait began (Unix ms).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_since: Option<i64>,
    /// When the latest wait expires (Unix ms).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// The inputs rendered when the gate was reached; absent before. A
    /// secret one is `{"secret_input": "<the Run's input>"}`, never its value.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub inputs: Option<serde_json::Value>,
    pub outputs: Vec<GateOutputDto>,
}

/// The per-step facts [`step_views`] adds to `GET /v1/runs/{id}`.
#[derive(Default)]
pub(crate) struct StepOriginView {
    pub origin: Vec<OriginLinkDto>,
    pub plugin_gate: Option<PluginGateViewDto>,
    /// The gate is an Environment approval gate (ADR-0078 §1), as Run
    /// creation decided and stored it.
    pub environment_approval_gate: bool,
    /// A `manual` gate's `gate.approve_when` (ADR-0091 §2).
    pub approve_when: Option<String>,
    /// The Step's `skip_when` (ADR-0094), on a gate or a container Step.
    pub skip_when: Option<String>,
}

/// One input in the scope of a Step's invocation.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BoundInputDto {
    pub name: String,
    /// `literal` (a value known at compile: the caller's literal or the
    /// input's default), `template` (the caller's `${{ … }}`, rendered at
    /// launch), `file` (a library file input bound to the Run's file input)
    /// or `secret` (a secret input bound to the Run's).
    pub kind: String,
    /// The literal value, the template text, or for a file
    /// `{input, path}`: the Run's file input and where the Step finds it. For
    /// a secret, the name of the Run's secret input.
    #[schema(value_type = Object)]
    pub bound: serde_json::Value,
}

/// A Step's image, command and env as its launch renders them.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RenderedSpecDto {
    pub image: String,
    pub command: Vec<String>,
    /// `[name, value]` pairs.
    pub env: Vec<(String, String)>,
}

/// One library or plugin gate a Run's Steps were inlined from.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct InvokedDto {
    /// `file`, `library` or `plugin`.
    pub kind: String,
    /// A repo-relative path (`file`), the library name (`library`) or the
    /// plugin installation and gate (`plugin`).
    pub name: String,
    /// Where an installed library comes from, at its commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// SHA-256 of the library source (or of the plugin's approved manifest).
    pub content_hash: String,
    /// The Steps of the Run inlined through it, directly or through another
    /// library, in the Run's order.
    pub steps: Vec<String>,
}

/// `GET /v1/runs/{id}/manifest`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RunManifestDto {
    /// Whether the Pipeline file was recorded when the Run was created.
    /// `false` for an inline Run and for a Run created before the file was
    /// recorded; `path`, `sha` and `source` are then absent.
    pub recorded: bool,
    /// The repo-relative path of the Pipeline file (`.scarab/ci.yaml`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The commit the file was read at; absent when it was read at a
    /// symbolic ref no commit was resolved for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    /// The file as read from the forge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The libraries and plugin gates the Run's Steps were inlined from,
    /// once each, in the order the Run first uses them. Read from the stored
    /// IR, so it is filled for an unrecorded Run too.
    pub invoked: Vec<InvokedDto>,
}

/// `GET /v1/runs/{id}/steps/{step}/origin`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct StepOriginDto {
    pub step: String,
    /// The Pipeline the Run was created from, by name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
    /// The invoke chain, outermost first. Empty for a Step written in the
    /// Pipeline file itself.
    pub chain: Vec<OriginLinkDto>,
    /// The inputs bound in the Step's own invocation. Empty for a Step
    /// written in the Pipeline file.
    pub inputs: Vec<BoundInputDto>,
    /// The Step rendered as its launch renders it; absent before its first
    /// launch, for a gate, or when it does not render.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rendered: Option<RenderedSpecDto>,
    /// Why `rendered` is absent. Not set for a gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub render_note: Option<String>,
}

// ---------------------------------------------------------------------------
// Views
// ---------------------------------------------------------------------------

/// The yanks in the Run's org among the library versions its Steps use.
async fn yanks_of(
    st: &AppState,
    run: &RunId,
    ir: &Ir,
) -> Result<BTreeMap<String, scarab_policy::library::LibraryYank>, ApiError> {
    let Some(store) = st.libraries.as_deref() else {
        return Ok(BTreeMap::new());
    };
    let hashes: BTreeSet<String> = ir
        .steps
        .iter()
        .flat_map(|s| s.origin.iter())
        .filter(|o| o.kind == "library")
        .map(|o| o.content_hash.clone())
        .collect();
    if hashes.is_empty() {
        return Ok(BTreeMap::new());
    }
    let Some((org, _)) = st.db.run_tenant(run).await? else {
        return Ok(BTreeMap::new());
    };
    let hashes: Vec<String> = hashes.into_iter().collect();
    let yanks = store.yanked(&org, &hashes).await?;
    Ok(yanks
        .into_iter()
        .map(|y| (y.content_hash.clone(), y))
        .collect())
}

fn link(
    o: &IrOrigin,
    yanks: &BTreeMap<String, scarab_policy::library::LibraryYank>,
) -> OriginLinkDto {
    OriginLinkDto {
        kind: o.kind.clone(),
        name: o.name.clone(),
        source: o.source.clone(),
        content_hash: o.content_hash.clone(),
        yanked: o.kind == "library" && yanks.contains_key(&o.content_hash),
    }
}

/// The origin and plugin-gate view of every step of `run`, by step id, the
/// Run's yanked library versions, and the Environment the Run names.
pub(crate) async fn step_views(
    st: &AppState,
    run: &RunId,
    steps: &[StepRun],
) -> Result<StepViews, ApiError> {
    let ir = read_ir(st, run).await?;
    let yanks = yanks_of(st, run, &ir).await?;
    let attempts: HashMap<&str, &StepRun> = steps.iter().map(|s| (s.step.0.as_str(), s)).collect();
    let mut views = HashMap::new();
    let mut yanked: BTreeMap<String, RunYankDto> = BTreeMap::new();
    for s in &ir.steps {
        let origin: Vec<OriginLinkDto> = s.origin.iter().map(|o| link(o, &yanks)).collect();
        for o in s.origin.iter().filter(|o| o.kind == "library") {
            if let Some(y) = yanks.get(&o.content_hash) {
                yanked
                    .entry(o.content_hash.clone())
                    .or_insert_with(|| RunYankDto {
                        name: o.name.clone(),
                        content_hash: y.content_hash.clone(),
                        reason: y.reason.clone(),
                        yanked_by: y.yanked_by.clone(),
                        yanked_at: y.yanked_at,
                        steps: Vec::new(),
                    })
                    .steps
                    .push(s.id.clone());
            }
        }
        let plugin_gate = match &s.plugin_gate {
            Some(g) => {
                Some(plugin_gate_view(st, run, s, g, attempts.get(s.id.as_str()).copied()).await?)
            }
            None => None,
        };
        let environment_approval_gate = ir.is_environment_approval_gate(s);
        let approve_when = s
            .gate
            .as_ref()
            .filter(|g| g.kind() == Some("manual"))
            .and_then(|g| g.approve_when.clone());
        let skip_when = s.skip_when.clone();
        if !origin.is_empty()
            || plugin_gate.is_some()
            || environment_approval_gate
            || approve_when.is_some()
            || skip_when.is_some()
        {
            views.insert(
                s.id.clone(),
                StepOriginView {
                    origin,
                    plugin_gate,
                    environment_approval_gate,
                    approve_when,
                    skip_when,
                },
            );
        }
    }
    // Who yanked or killed shows by handle (ADR-0080 §3).
    let yanked: Vec<RunYankDto> = yanked.into_values().collect();
    let people = st
        .people(
            yanked.iter().map(|y| y.yanked_by.as_str()).chain(
                views
                    .values()
                    .filter_map(|v| v.plugin_gate.as_ref()?.killed_by.as_deref()),
            ),
        )
        .await;
    let mut yanked = yanked;
    for y in &mut yanked {
        people.show_one(&mut y.yanked_by);
    }
    for v in views.values_mut() {
        if let Some(by) = v.plugin_gate.as_mut().and_then(|g| g.killed_by.as_mut()) {
            people.show_one(by);
        }
    }
    Ok(StepViews {
        views,
        yanked,
        environment: ir.environment,
    })
}

/// What [`step_views`] reads from a Run's stored IR.
pub(crate) struct StepViews {
    /// The origin and plugin-gate view of every step, by step id.
    pub views: HashMap<String, StepOriginView>,
    /// The Run's yanked library versions.
    pub yanked: Vec<RunYankDto>,
    /// The Environment the Run names, if any.
    pub environment: Option<String>,
}

async fn plugin_gate_view(
    st: &AppState,
    run: &RunId,
    s: &IrStep,
    g: &IrPluginGate,
    step: Option<&StepRun>,
) -> Result<PluginGateViewDto, ApiError> {
    let step_id = StepId(s.id.clone());
    let wait = step.and_then(|r| r.attempts.last());
    let waiting_since = wait.map(|a| a.started_at.0);
    let inputs = match wait {
        Some(a) => st.db.gate_wait_inputs(run, &step_id, &a.id).await?,
        None => None,
    };
    let released = st.db.step_results(run, &step_id).await?;
    let expires_after = s.gate.as_ref().and_then(|g| g.expires_after).map(u64::from);
    let installation = match (st.plugins.as_deref(), st.db.run_tenant(run).await?) {
        (Some(p), Some((org, _))) => p
            .stored_installation(&org, &g.installation)
            .await
            .ok()
            .flatten(),
        _ => None,
    };
    // Read from the gate's row, not the IR: the IR holds only the names a
    // step gave, never `default`.
    let stored = st.db.gate_connections(run, &step_id).await?;
    let connections = match installation.as_ref().and_then(|i| i.manifest()) {
        Some(manifest) => scarab_plugin::chosen_connections(manifest, stored.as_ref()),
        None => stored.unwrap_or_default(),
    };
    let (plugin_state, killed_by, killed_at) = match installation {
        Some(StoredInstallation::Readable(i)) => (Some(i.state.as_str()), i.killed_by, i.killed_at),
        // Turned off says more than unreadable: only an admin undoes it.
        Some(StoredInstallation::Unreadable(u)) if u.state == Some(InstallationState::Killed) => (
            Some(InstallationState::Killed.as_str()),
            u.killed_by,
            u.killed_at,
        ),
        Some(StoredInstallation::Unreadable(_)) => (Some("unreadable"), None, None),
        None => (None, None, None),
    };
    Ok(PluginGateViewDto {
        releaser: format!("plugin:{}", g.installation),
        installation: g.installation.clone(),
        gate: g.gate.clone(),
        connections,
        plugin_state: plugin_state.map(str::to_string),
        killed_by,
        killed_at,
        expires_after,
        waiting_since,
        expires_at: match (waiting_since, expires_after) {
            (Some(at), Some(secs)) => Some(at.saturating_add((secs as i64).saturating_mul(1000))),
            _ => None,
        },
        inputs,
        outputs: g
            .outputs
            .iter()
            .map(|o| GateOutputDto {
                name: o.name.clone(),
                r#type: o.r#type.clone(),
                value: released.get(&o.name).cloned(),
            })
            .collect(),
    })
}

/// The libraries and plugin gates `ir`'s Steps were inlined from, once each
/// by (kind, name, content hash), in the order the Steps first name them.
/// The gate an Environment or Fork Run approval added is not invoked, so it
/// is left out.
fn invoked(ir: &Ir) -> Vec<InvokedDto> {
    let added =
        |kind: &str| kind == "environment" || kind == scarab_pipeline::FORK_RUN_APPROVAL_GATE_KIND;
    let mut out: Vec<InvokedDto> = Vec::new();
    for step in &ir.steps {
        for o in step.origin.iter().filter(|o| !added(&o.kind)) {
            let seen = out
                .iter_mut()
                .find(|i| i.kind == o.kind && i.name == o.name && i.content_hash == o.content_hash);
            match seen {
                Some(i) => {
                    if !i.steps.contains(&step.id) {
                        i.steps.push(step.id.clone());
                    }
                }
                None => out.push(InvokedDto {
                    kind: o.kind.clone(),
                    name: o.name.clone(),
                    source: o.source.clone(),
                    content_hash: o.content_hash.clone(),
                    steps: vec![step.id.clone()],
                }),
            }
        }
    }
    out
}

/// The Pipeline file a Run was created from, and the libraries and plugin
/// gates its Steps were inlined from. Read on the Run's Project.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/manifest",
    params(("id" = String, Path, description = "run id")),
    summary = "The Pipeline file a Run was created from",
    responses(
        (status = 200, body = RunManifestDto),
        (status = 404, description = "no such run")
    )
)]
pub(crate) async fn get_run_manifest(
    State(st): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<RunManifestDto>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    let file = st.db.run_pipeline_source(&run).await?;
    let ir = read_ir(&st, &run).await?;
    Ok(Json(RunManifestDto {
        recorded: file.is_some(),
        path: file.as_ref().map(|f| f.path.clone()),
        sha: file.as_ref().and_then(|f| f.sha.clone()),
        source: file.map(|f| f.source),
        invoked: invoked(&ir),
    }))
}

/// The inputs bound in a Step's own invocation, from its stored scope.
fn bound_inputs(scope: Option<&serde_json::Value>) -> Vec<BoundInputDto> {
    let Some(bound) = scope
        .and_then(|s| s.pointer("/inputs/bound"))
        .and_then(|b| b.as_object())
    else {
        return Vec::new();
    };
    bound
        .iter()
        .filter_map(|(name, b)| {
            let v = b.get("value")?;
            let (kind, bound) = if let Some(l) = v.get("literal") {
                ("literal", l.clone())
            } else if let Some(f) = v.get("file") {
                (
                    "file",
                    serde_json::json!({ "input": f.get("input")?, "path": f.get("path")? }),
                )
            } else if let Some(input) = v.get("secret") {
                ("secret", input.clone())
            } else {
                ("template", v.get("template")?.clone())
            };
            Some(BoundInputDto {
                name: name.clone(),
                kind: kind.into(),
                bound,
            })
        })
        .collect()
}

/// Where a Step comes from: its invoke chain, the inputs bound in its
/// invocation, and its image, command and env rendered as its launch renders
/// them. Read on the Run's Project.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/origin",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded")
    ),
    summary = "Where a Step comes from",
    responses(
        (status = 200, body = StepOriginDto),
        (status = 404, description = "no such run or step")
    )
)]
pub(crate) async fn get_step_origin(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
) -> Result<Json<StepOriginDto>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    let ir = read_ir(&st, &run).await?;
    let s = ir
        .steps
        .iter()
        .find(|s| s.id == step)
        .ok_or(ApiError::NotFound)?;
    let yanks = yanks_of(&st, &run, &ir).await?;
    let step_id = StepId(step.clone());
    let launched = st
        .db
        .steps_of_run(&run)
        .await?
        .into_iter()
        .find(|r| r.step == step_id)
        .is_some_and(|r| !r.attempts.is_empty());
    let (rendered, render_note) = match st.db.step_spec(&run, &step_id).await? {
        _ if s.plugin_gate.is_some() => (None, None),
        None => (None, None),
        Some(_) if !launched => (None, Some("the Step renders when it launches".to_string())),
        Some(spec) => {
            match scarab_engine::render::render_launch_spec(st.db.as_ref(), &run, &step_id, spec)
                .await?
            {
                Ok(r) => (
                    Some(RenderedSpecDto {
                        image: r.image,
                        command: r.command,
                        env: r.env,
                    }),
                    None,
                ),
                Err(why) => (None, Some(format!("it does not render: {why}"))),
            }
        }
    };
    Ok(Json(StepOriginDto {
        step: s.id.clone(),
        pipeline: st.db.run_pipeline(&run).await?,
        chain: s.origin.iter().map(|o| link(o, &yanks)).collect(),
        inputs: bound_inputs(s.scope.as_ref()),
        rendered,
        render_note,
    }))
}

#[cfg(test)]
mod tests {
    use super::bound_inputs;

    /// Each kind of binding a Step's scope stores reads as its kind: a
    /// library file input as `file` with the Run's input and its path.
    /// Kills: a `{"file": …}` binding dropped from the Step's origin, or
    /// shown as a literal.
    #[test]
    fn a_file_binding_reads_as_a_file() {
        let scope = serde_json::json!({ "inputs": { "bound": {
            "doc": { "value": { "file": {
                "input": "notes", "path": "docs/in.md", "max_size": 4
            } } },
            "env": { "value": { "literal": "prod" } },
            "tag": { "value": { "template": "${{ inputs.v }}" } },
        } } });
        let got: Vec<(String, String, serde_json::Value)> = bound_inputs(Some(&scope))
            .into_iter()
            .map(|b| (b.name, b.kind, b.bound))
            .collect();
        assert_eq!(
            got,
            [
                (
                    "doc".to_string(),
                    "file".to_string(),
                    serde_json::json!({ "input": "notes", "path": "docs/in.md" })
                ),
                (
                    "env".to_string(),
                    "literal".to_string(),
                    serde_json::json!("prod")
                ),
                (
                    "tag".to_string(),
                    "template".to_string(),
                    serde_json::json!("${{ inputs.v }}")
                ),
            ]
        );
    }
}
