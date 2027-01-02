//! What a repo offers to dispatch: its pipelines at a ref, its refs, and one
//! pipeline's declared inputs.

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use scarab_identity::Action;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::runs::pipelines::steps::{
    planned_run, PipelineEnvironmentDto, PipelineStepDto, PlannedRun,
};
use crate::auth::{authorize_scoped, authorize_scoped_caller};
use crate::base::error::ApiError;
use crate::base::forge::logged_words;
use crate::launch::admission::{
    installed_libraries, prefetch_libs_and_compile, CompileErrorResponse,
};
use crate::launch::dispatch::{
    read_named_pipeline, resolve_dispatch_ref, resolve_ref_commit, runs_fork_code, DispatchError,
};
use crate::launch::origin::{bare_pipeline_name, cap_pipeline_name, is_pipeline_file, CONFIG_DIR};
use crate::launch::persist::DispatchKind;
use crate::state::AppState;
use crate::step_up::ops;

/// Query for the manual-dispatch catalog + interface describe endpoints
/// (ADR-0043 §4): the ref to read the config at. Resolved to a concrete commit
/// SHA, which is echoed back so the form and the eventual dispatch see
/// byte-identical config. Absent = `HEAD`. Another key is 400, naming it
/// (flow audit 0.14.0 L4).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineRefQuery {
    #[serde(default = "default_pipeline_ref")]
    pub r#ref: String,
}

fn default_pipeline_ref() -> String {
    "HEAD".to_string()
}

/// `GET /v1/repos/{org}/{repo}/pipelines?ref=` body: the manually-dispatchable
/// catalog at a ref. Lightweight — each entry is an `on:`-only
/// read, not a full compile. `sha` is the ref resolved to a concrete commit.
#[derive(Debug, Serialize, ToSchema)]
pub struct PipelineCatalogResponse {
    /// The ref resolved to a concrete commit — the catalog reflects this exact
    /// commit, and a subsequent describe/dispatch should pin to it.
    pub sha: String,
    /// Every `.scarab/*.{yaml,yml}` at the commit (excluding `.scarab/lib/**`
    /// and files marked `kind: library`), path-sorted.
    pub pipelines: Vec<CatalogEntry>,
}

/// One pipeline in the dispatch catalog: its selection `name` and whether it
/// opts into `manual` / `api` dispatch (its `on:` includes that trigger).
#[derive(Debug, Serialize, ToSchema)]
pub struct CatalogEntry {
    /// What a describe/dispatch call passes as `pipeline`: the bare name
    /// (e.g. `deploy`), or the file's path (`.scarab/deploy.yml`) when a
    /// `.yaml` and a `.yml` share the bare name.
    pub name: String,
    /// The name its Runs carry (a Run's `pipeline`), when that is not `name`:
    /// the file's `name:`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_name: Option<String>,
    /// The file's `display_category:`, the heading to list it under. Display
    /// only. Absent when it has none, or one that does not compile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_category: Option<String>,
    /// This pipeline declares `on: manual` — it appears in the human catalog.
    pub manual: bool,
    /// This pipeline declares `on: api` — its programmatic dispatch sibling.
    pub api: bool,
    /// Set when this single file failed to parse — the rest of the catalog still
    /// lists (a broken sibling does not fail the whole listing).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl CatalogEntry {
    /// The entry of the file at `path` that reads as `facts`.
    fn read(name: String, path: &str, facts: scarab_pipeline::CatalogFacts) -> Self {
        let run_name = facts.name.as_deref().map(cap_pipeline_name);
        let run_name = run_name.unwrap_or_else(|| bare_pipeline_name(path));
        CatalogEntry {
            run_name: (run_name != name).then_some(run_name),
            display_category: facts.display_category,
            manual: facts.triggers.0.contains_key("manual"),
            api: facts.triggers.0.contains_key("api"),
            error: None,
            name,
        }
    }

    /// The entry of a file that cannot be read.
    fn unreadable(name: String, error: String) -> Self {
        CatalogEntry {
            name,
            run_name: None,
            display_category: None,
            manual: false,
            api: false,
            error: Some(error),
        }
    }
}

/// Query for the ref picker (ADR-0046): an optional case-insensitive substring
/// the ref name must contain. Absent/blank returns every branch and tag.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefsQuery {
    #[serde(default)]
    pub q: Option<String>,
}

/// `GET /v1/repos/{org}/{repo}/refs?q=` body: the repo's branches and tags for a
/// searchable ref picker. Scoped to branches + tags — recent commits
/// and open-PR head-refs are a deliberate follow-up, not part of v1.
#[derive(Debug, Serialize, ToSchema)]
pub struct RefsResponse {
    /// Branches first, then tags; each group name-sorted.
    pub refs: Vec<RefDto>,
    /// The repo's default branch (`main`, `master`, …), which the picker
    /// starts on. Absent when the forge could not say; the picker then reads
    /// the catalog at `HEAD`.
    pub default_branch: Option<String>,
}

/// One branch or tag: its kind, bare name, and the short SHA of the commit it
/// points at (a resolved-SHA hint for the picker row). The full SHA is
/// intentionally omitted — selecting a ref re-resolves it through the pipelines
/// endpoint, which is the authority on the pinned commit.
#[derive(Debug, Serialize, ToSchema)]
pub struct RefDto {
    /// `branch` or `tag`.
    pub kind: String,
    /// The bare ref name (no `refs/{heads,tags}/` prefix), e.g. `main`, `v0.3.1`.
    pub name: String,
    /// The 7-char short SHA of the commit the ref points at.
    pub short_sha: String,
}

/// `GET /v1/repos/{org}/{repo}/pipelines/{name}/interface?ref=` body: the
/// compiled, typed launch-parameter schema for ONE selected pipeline, and the
/// Steps its Run would have. The inputs are a pure function of the compiled
/// IR — the same compile path dispatch rides — so the form and the run
/// validate against byte-identical specs.
#[derive(Debug, Serialize, ToSchema)]
pub struct PipelineInterfaceResponse {
    /// The ref resolved to a concrete commit — the interface reflects this exact
    /// commit; a subsequent dispatch should pin to it.
    pub sha: String,
    /// This pipeline opts into `manual` dispatch (`on: manual`).
    pub manual: bool,
    /// This pipeline opts into `api` dispatch (`on: api`).
    pub api: bool,
    /// The declared typed launch parameters (name, type, required, default,
    /// options, validate, description) — the compiled `interface.inputs`.
    #[schema(value_type = Vec<Object>)]
    pub inputs: Vec<scarab_pipeline::ParamSpec>,
    /// The Steps each secret input's value goes to, by input name: no other
    /// Step gets it. Omitted when the pipeline has none.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub secret_steps: std::collections::BTreeMap<String, Vec<SecretStepDto>>,
    /// The Steps and gates a Run started now would have, in the pipeline's
    /// order, with the approval gate its Environment adds. Read before the
    /// inputs are known, so a Step that its `when:` leaves out of the Run is
    /// listed too. A token without `settings.read` gets them as the file has
    /// them, with no gate added.
    pub steps: Vec<PipelineStepDto>,
    /// The Environment it names, if it names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<PipelineEnvironmentDto>,
    /// Why its Environment would refuse a Run started now from this ref. A
    /// Run can still be refused for what is known only when it is started:
    /// its inputs, or a Policy of the org.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// A Step a secret input's value goes to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SecretStepDto {
    pub step: String,
    /// The library whose Step it is, when it is not the pipeline's own: an
    /// installed library's name, or the path of a library file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    /// The plugin installation that gets the value, when the Step is its gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
}

/// The Steps of `ir` that get each secret input, in the pipeline's order.
fn secret_steps(
    ir: &scarab_pipeline::PipelineIr,
) -> std::collections::BTreeMap<String, Vec<SecretStepDto>> {
    use scarab_pipeline::OriginKind;
    let mut out = std::collections::BTreeMap::<String, Vec<SecretStepDto>>::new();
    for step in &ir.steps {
        // The innermost link wrote the Step.
        let from = |kinds: &[OriginKind]| {
            let wrote = step.origin.last().filter(|o| kinds.contains(&o.kind));
            wrote.map(|o| o.name.clone())
        };
        for named in &step.secret_inputs {
            let steps = out.entry(named.input.clone()).or_default();
            if steps.last().is_none_or(|s| s.step != step.id) {
                steps.push(SecretStepDto {
                    step: step.id.clone(),
                    library: from(&[OriginKind::File, OriginKind::Library]),
                    plugin: from(&[OriginKind::Plugin]),
                });
            }
        }
    }
    out
}

/// List the pipelines a person can start at a ref
///
/// The manually-dispatchable catalog at a ref. Resolves `ref` to a
/// concrete commit (echoed back), enumerates every `.scarab/*.{yaml,yml}` at it
/// (direct children only — `.scarab/lib/**` is excluded, mirroring webhook
/// discovery, and so is a file marked `kind: library`), and reports each
/// pipeline's `manual`/`api` opt-in from a
/// **lightweight `on:`-only parse** (no `invoke:` pre-fetch, no full compile —
/// that cost is deferred to the on-selection interface read). A single file that
/// fails to parse is flagged with an `error` rather than failing the whole list;
/// an absent `.scarab/` yields an empty catalog, not an error. Read capability.
#[utoipa::path(
    get,
    path = "/v1/repos/{org}/{repo}/pipelines",
    params(
        ("org" = String, Path, description = "repo owner"),
        ("repo" = String, Path, description = "repo name"),
        ("ref" = Option<String>, Query, description = "ref to read the config at (default HEAD)")
    ),
    responses((status = 200, description = "dispatch catalog at the resolved commit", body = PipelineCatalogResponse))
)]
pub(crate) async fn list_pipelines(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    Query(q): Query<PipelineRefQuery>,
) -> Result<Json<PipelineCatalogResponse>, ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let forge = st
        .forge
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no forge configured".into()))?;
    let repo = scarab_forge::RepoRef {
        owner: org,
        name: repo,
    };

    // Resolve the ref to a concrete commit as a dispatch of it would; the
    // catalog reflects exactly it.
    let sha = resolve_ref_commit(forge.as_ref(), &repo, &q.r#ref).await?;

    // Enumerate the pipeline files. An absent `.scarab/` is an empty list by
    // the adapters' contract; any error is the forge's, never an empty
    // catalog (flow audit 0.14.0 L8).
    let entries = forge
        .list_dir_at_ref(&repo, &sha, CONFIG_DIR)
        .await
        .map_err(|e| {
            ApiError::BadRequest(format!(
                "could not list `{CONFIG_DIR}/`: {}",
                logged_words(&e)
            ))
        })?;
    let mut paths: Vec<String> = entries
        .into_iter()
        .filter(|p| is_pipeline_file(p))
        .collect();
    paths.sort();
    // A `.yaml` and a `.yml` of one bare name are two pipelines: each is
    // named by its path, which a dispatch reads verbatim.
    let shared = |name: &str| {
        paths
            .iter()
            .filter(|p| bare_pipeline_name(p) == name)
            .count()
            > 1
    };

    let mut pipelines = Vec::with_capacity(paths.len());
    for path in &paths {
        let bare = bare_pipeline_name(path);
        let name = if shared(&bare) { path.clone() } else { bare };
        let entry = match forge.read_file_at_ref(&repo, &sha, path).await {
            Ok(bytes) => match String::from_utf8(bytes) {
                // A library is not dispatchable (ADR-0076 §2): leave it out.
                Ok(yaml) if scarab_pipeline::is_library(&yaml) => continue,
                // Lightweight: no compile (ADR-0043 §4).
                Ok(yaml) => match scarab_pipeline::catalog_of(&yaml) {
                    Ok(facts) => CatalogEntry::read(name, path, facts),
                    Err(e) => CatalogEntry::unreadable(name, e.to_string()),
                },
                Err(_) => CatalogEntry::unreadable(name, "config is not valid UTF-8".into()),
            },
            // A file that vanished between list and read → skip it.
            Err(scarab_forge::ForgeError::NotFound(_)) => continue,
            // Any other error is listed against the file, as a parse error
            // is, so the pipeline is not missing from the catalog.
            Err(e) => CatalogEntry::unreadable(
                name,
                format!("could not read the file: {}", logged_words(&e)),
            ),
        };
        pipelines.push(entry);
    }

    Ok(Json(PipelineCatalogResponse { sha, pipelines }))
}

/// List a repository's branches and tags
///
/// `GET /v1/repos/{org}/{repo}/refs?q=` — the repo's branches and tags for a
/// searchable ref picker, backed by the repo's `ForgeConnection`.
/// `q`, when set, is a case-insensitive substring the ref name must contain
/// (applied by the adapter, since neither forge's list API takes a search
/// param). Branches sort before tags, each group name-ascending, so the picker
/// order is stable regardless of forge return order. Scoped to branches + tags.
/// Read capability.
#[utoipa::path(
    get,
    path = "/v1/repos/{org}/{repo}/refs",
    params(
        ("org" = String, Path, description = "repo owner"),
        ("repo" = String, Path, description = "repo name"),
        ("q" = Option<String>, Query, description = "case-insensitive substring the ref name must contain")
    ),
    responses((status = 200, description = "the repo's branches and tags", body = RefsResponse))
)]
pub(crate) async fn list_refs(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    Query(q): Query<RefsQuery>,
) -> Result<Json<RefsResponse>, ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let forge = st
        .forge
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no forge configured".into()))?;
    let repo = scarab_forge::RepoRef {
        owner: org,
        name: repo,
    };

    let mut refs = forge
        .list_refs(&repo, q.q.as_deref())
        .await
        .map_err(|e| ApiError::BadRequest(logged_words(&e)))?;

    // Branches before tags, each group name-sorted — a stable picker order.
    let rank = |k: &scarab_forge::RefKind| matches!(k, scarab_forge::RefKind::Tag) as u8;
    refs.sort_by(|a, b| {
        rank(&a.kind)
            .cmp(&rank(&b.kind))
            .then_with(|| a.name.cmp(&b.name))
    });

    let refs = refs
        .into_iter()
        .map(|r| RefDto {
            kind: match r.kind {
                scarab_forge::RefKind::Branch => "branch",
                scarab_forge::RefKind::Tag => "tag",
            }
            .to_string(),
            name: r.name,
            short_sha: r.sha.chars().take(7).collect(),
        })
        .collect();

    // Best-effort: a forge that cannot name the default branch still lists
    // its refs, and the picker falls back to `HEAD`.
    let default_branch = match forge.default_branch(&repo).await {
        Ok(branch) => Some(branch),
        Err(e) => {
            tracing::warn!(
                repo = %format!("{}/{}", repo.owner, repo.name),
                error = %e,
                "could not read the default branch for the ref picker"
            );
            None
        }
    };

    Ok(Json(RefsResponse {
        refs,
        default_branch,
    }))
}

/// Get a pipeline's launch parameters
///
/// The compiled, typed launch-parameter schema for one selected pipeline
/// — the on-selection describe. Resolves `ref` to a concrete
/// commit (echoed back), reads the named pipeline there, and **fully compiles**
/// it (reusing the shared [`prefetch_libs_and_compile`] — this is where the
/// lib-prefetch cost is justified), returning `interface.inputs` as typed
/// [`ParamSpec`](scarab_pipeline::ParamSpec)s. The inputs are a pure function of
/// the compiled IR — the same path dispatch rides, no parallel parser — so a
/// compile error surfaces as a structured 4xx (never a 500), identical to
/// dispatch. Read capability.
#[utoipa::path(
    get,
    path = "/v1/repos/{org}/{repo}/pipelines/{name}/interface",
    params(
        ("org" = String, Path, description = "repo owner"),
        ("repo" = String, Path, description = "repo name"),
        ("name" = String, Path, description = "the pipeline: a bare name (`deploy`), a file name (`deploy.yml`) or a `.scarab/` path, percent-encoded"),
        ("ref" = Option<String>, Query, description = "ref to read the config at (default HEAD)")
    ),
    responses(
        (status = 200, description = "the compiled typed parameter schema", body = PipelineInterfaceResponse),
        (status = 404, description = "no pipeline by that name at the ref"),
        (status = 400, description = "the pipeline failed to compile: each error with its fields; or `name` is not a name, a file name or a path of a file directly under `.scarab/`", body = CompileErrorResponse)
    )
)]
pub(crate) async fn pipeline_interface(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo, name)): Path<(String, String, String)>,
    Query(q): Query<PipelineRefQuery>,
) -> Result<Json<PipelineInterfaceResponse>, ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    let caller = authorize_scoped_caller(&st, &headers, Action::Read, Some(&scope)).await?;
    let forge = st
        .forge
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no forge configured".into()))?;
    let forge = forge.as_ref();
    let repo = scarab_forge::RepoRef {
        owner: org,
        name: repo,
    };

    // Resolve the ref → SHA (echoed back), read the named pipeline there, and
    // fully compile — mapping each failure to a structured 4xx via DispatchError
    // (the same shape dispatch uses: not-found → 404, compile/forge → 400).
    let mut resolved: Option<String> = None;
    let interface = async {
        // The commit a dispatch of the same ref pins, so the form and the
        // run read the same config.
        let at = resolve_dispatch_ref(forge, &repo, &q.r#ref).await?;
        let sha = at.sha.clone();
        resolved = Some(sha.clone());
        let (_, yaml) = read_named_pipeline(forge, &repo, &sha, &name).await?;
        let installed =
            installed_libraries(st.libraries.as_deref(), st.plugins.as_deref(), &repo.owner)
                .await
                .map_err(DispatchError::Db)?;
        let ir = prefetch_libs_and_compile(forge, &repo, &sha, &yaml, &installed).await?;
        // What the Environment asks for is read with `settings.read`, like
        // the Environment itself: a token without it gets the Steps as
        // written.
        let planned = if ir.environment.is_some() && caller.admits_operation(ops::SETTINGS_READ.id)
        {
            // As in a dispatch, but a forge that cannot answer only makes
            // the plan the stricter one.
            let fork = runs_fork_code(forge, &repo, &q.r#ref, &at)
                .await
                .unwrap_or(true);
            let event = DispatchKind::Manual.into_event(
                caller.principal.handle().to_string(),
                repo.clone(),
                at.sym,
                sha.clone(),
                None,
                fork,
                None,
            );
            planned_run(st.db.as_ref(), st.admission_ports(), &event, &repo, &ir).await?
        } else {
            PlannedRun::as_written(&ir)
        };
        Ok::<_, DispatchError>(PipelineInterfaceResponse {
            sha,
            steps: planned.steps,
            environment: planned.environment,
            refused: planned.refused,
            manual: ir.triggers.0.contains_key("manual"),
            api: ir.triggers.0.contains_key("api"),
            secret_steps: secret_steps(&ir),
            inputs: ir.interface.inputs,
        })
    }
    .await;

    match interface {
        Ok(i) => Ok(Json(i)),
        // A compile failure answers with each error's fields (ADR-0076), so
        // the form can show what is wrong and the fix line by line.
        Err(DispatchError::Pipeline(text)) => Err(CompileErrorResponse::from_text(
            format!("pipeline: {text}"),
            resolved,
        )
        .into_api_error()),
        Err(e) => Err(e.into()),
    }
}
