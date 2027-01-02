//! Secrets and per-repo Environments: writing, listing and deleting a
//! secret, the coverage matrix of a repo and of an org, and silencing a
//! cell of it. [`secret_match`] is the leak check: pasted text compared
//! with every value the org holds.

pub mod secret_match;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use scarab_identity::Action;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::org_environments::while_environment_exists;
use crate::auth::{authorize_scoped, authorize_scoped_caller};
use crate::base::error::{ApiError, BodyRules, StrictJson};
use crate::base::orgs::{note_org, rbac_scope, refuse_reserved_secret_org, secret_err};
use crate::state::AppState;
use crate::step_up::GuardCtx;

/// `POST /v1/secrets` body: define (or overwrite) a secret at a scope. The
/// `value` is **write-only** — no endpoint ever returns it. Another key is
/// 400, naming it (flow audit C21): a dropped `project` would store the
/// org's value.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutSecretRequest {
    /// Owning org (required).
    pub org: String,
    /// Repo, for a repo- or environment-scoped secret.
    #[serde(default)]
    pub repo: Option<String>,
    /// Environment, for an environment-scoped secret: with `repo`, that
    /// repository's value for the Environment; without, the org's value for
    /// it, which every repository's Runs there get unless they set their own.
    #[serde(default)]
    pub environment: Option<String>,
    /// Secret name (the key steps reference).
    pub name: String,
    /// Secret value — stored envelope-encrypted, never returned.
    pub value: String,
}

/// The name and value rules, which the step-up guard also applies before it
/// asks for a passkey (flow audit 0.14.0 L45).
impl BodyRules for PutSecretRequest {
    fn refusal(&self) -> Option<String> {
        if self.name.is_empty() {
            return Some("name is required".into());
        }
        // A name a step's `secrets:` entry cannot name would be stored and
        // never delivered (flow audit C22). Refused on write only: a stored
        // one can still be listed and deleted.
        if !scarab_pipeline::is_secret_file_name(&self.name) {
            return Some(format!(
                "secret name `{}` cannot be referenced by a pipeline: use `A-Z`, `a-z`, `0-9`, \
                 `.`, `_` and `-`, not starting with `.`, at most 253 characters",
                self.name.escape_debug()
            ));
        }
        // An empty value would reach a step as an empty file, where an
        // unset key fails the step and names it (flow audit 0.14.0 L51).
        if self.value.is_empty() {
            return Some(format!(
                "secret `{}` has an empty value; give it a value, or delete it",
                self.name
            ));
        }
        None
    }
}

/// Scope selector for listing/deleting secrets (query params). Another
/// parameter is 400, naming it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretScopeQuery {
    pub org: String,
    pub repo: Option<String>,
    pub environment: Option<String>,
    /// Secret name — required for delete, ignored for list.
    pub name: Option<String>,
}

/// `GET /v1/secrets` body: the secret **names** at a scope. Values are never
/// listed.
#[derive(Debug, Serialize, ToSchema)]
pub struct SecretListResponse {
    pub names: Vec<String>,
}

/// `POST /v1/secrets` body when a value of the org was stored that some
/// repositories do not use.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgSecretStored {
    /// The enabled repositories with a value of their own in front of it, by
    /// name: their Runs go on getting that one.
    pub repositories_with_own: Vec<String>,
}

/// The column id of the repo-scope default in the coverage matrix (ADR-0060).
///
/// A reserved id rather than a separate field, so a row is one flat
/// `column -> status` map that the UI can index uniformly. An environment named
/// `""` is impossible, so it cannot collide.
pub const REPO_DEFAULT_COLUMN: &str = "";

/// `GET /v1/repos/{org}/{repo}/secrets/matrix` body: the advisory coverage view
/// and the model behind the *editor* for repo-
/// and environment-scoped values. For each key, its **effective** status per
/// column after inheritance; never a value.
#[derive(Debug, Serialize, ToSchema)]
pub struct SecretMatrix {
    /// Column ids in render order: [`REPO_DEFAULT_COLUMN`] first (the repo-scope
    /// default that the environments fall through to), then each environment.
    pub columns: Vec<String>,
    /// The repo's environments, in column order. A subset of `columns` — kept
    /// separate so a client can tell an environment column from the repo one
    /// without reasoning about the reserved id.
    pub environments: Vec<String>,
    pub keys: Vec<SecretMatrixRow>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SecretMatrixRow {
    pub key: String,
    /// `column id -> "set" | "inherited" | "unset" | "silenced"`.
    ///
    /// `set` = a value lives at exactly that scope · `inherited` = none here, but
    /// it resolves from a broader scope · `unset` = resolves to nothing ·
    /// `silenced` = unset **on purpose** (a coverage marker). Only a genuinely
    /// unset cell can be silenced: a marker never hides a real value.
    pub status: std::collections::BTreeMap<String, String>,
    /// For each `inherited` cell, the scope it resolves from — `"repo"`,
    /// `"org"`, or `"org_environment"` (the org's value for that column's
    /// Environment). Lets a cell say *what* it would be overriding, so an
    /// edit reads as "override the repo default" rather than an unexplained
    /// write.
    pub inherited_from: std::collections::BTreeMap<String, String>,
    /// For each `set` cell that hides a broader value, the scope it hides —
    /// `"repo"`, `"org"` or `"org_environment"`. The counterpart of `inherited_from`: a repo key that
    /// the org also defines reads as overriding the org, not as a lone key.
    pub overrides: std::collections::BTreeMap<String, String>,
}

/// `GET /v1/orgs/{org}/secrets/matrix`: the org's keys by scope.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgSecretMatrix {
    /// Column ids in render order: [`REPO_DEFAULT_COLUMN`] (`""`, the org
    /// default) first, then each org Environment.
    pub columns: Vec<String>,
    /// The org's Environments, in column order.
    pub environments: Vec<String>,
    pub keys: Vec<OrgSecretMatrixRow>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OrgSecretMatrixRow {
    pub key: String,
    /// `column id -> "set" | "inherited" | "unset"`: `inherited` is an
    /// Environment column with no org value of its own that falls through to
    /// the org default.
    pub status: std::collections::BTreeMap<String, String>,
    /// `column id -> repositories`, sorted: the repositories that set their
    /// own value in front of that column — their repository default in front
    /// of the org default, their value for an Environment in front of the
    /// org's value for it. An `inherited` column names both: the org default
    /// it falls to is behind each repository default as well. Absent for a
    /// column no repository overrides.
    pub repos_with_own: std::collections::BTreeMap<String, Vec<String>>,
}

/// `PUT …/secrets/matrix/silenced` body — and, as a query, the `DELETE`
/// selector: the one cell to annotate. Omitting `environment` addresses the
/// repo-scope default column. The Project is in the path, so unlike
/// [`SecretScopeQuery`] this carries no org/repo.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SilenceCellRequest {
    pub key: String,
    #[serde(default)]
    pub environment: Option<String>,
}

/// The secret scope `org`, `repo` and `environment` name: the Org's
/// without either, an Environment's with `environment` alone.
pub(crate) fn secret_scope(
    org: String,
    repo: Option<String>,
    environment: Option<String>,
) -> Result<scarab_secrets::SecretScope, ApiError> {
    if org.is_empty() {
        return Err(ApiError::BadRequest("org is required".into()));
    }
    // An empty name is no Environment: refused rather than read as one.
    if environment.as_deref() == Some("") {
        return Err(ApiError::BadRequest("environment must not be empty".into()));
    }
    match (repo, environment) {
        (None, None) => Ok(scarab_secrets::SecretScope::Org { org }),
        (Some(repo), None) => Ok(scarab_secrets::SecretScope::Repo { org, repo }),
        (Some(repo), Some(environment)) => Ok(scarab_secrets::SecretScope::EnvironmentProject {
            org,
            project: repo,
            environment,
        }),
        (None, Some(environment)) => {
            Ok(scarab_secrets::SecretScope::OrgEnvironment { org, environment })
        }
    }
}

/// The Project of `org` that `typed` names, spelled as the forge registry
/// stores it: matched by [`scarab_forge::project_name_key`], as the secret
/// store matches a scope's Project, so `web-api` finds `Web-API`. `Ok(None)`
/// when the org has no such Project. A server with no registry wired (some
/// tests) has no Project list to check against, and answers `typed` as
/// given.
async fn stored_project(st: &AppState, org: &str, typed: &str) -> Result<Option<String>, ApiError> {
    crate::base::orgs::stored_project_name(st.connections.as_deref(), org, typed).await
}

/// The repository a secret read, list or delete names: the Project as
/// stored when the org has it, else the name as typed, so a value left by
/// a repository since removed can still be listed and removed. The caller
/// is authorized on what this answers. A role binding names its Project
/// ignoring ASCII case too, so a role on `web-api` or on `Web-API` covers
/// the values of `Web-API` under every spelling of its name.
async fn project_or_typed(st: &AppState, org: &str, typed: String) -> Result<String, ApiError> {
    Ok(stored_project(st, org, &typed).await?.unwrap_or(typed))
}

/// Whether a value for `key` at `scope` replaces the org's own for that
/// Environment, or does already.
pub(crate) async fn replaces_org_environment_secret(
    secrets: &dyn scarab_secrets::SecretProvider,
    scope: &scarab_secrets::SecretScope,
    key: &str,
) -> Result<bool, scarab_secrets::SecretError> {
    use scarab_secrets::SecretScope::{EnvironmentProject, OrgEnvironment};
    let EnvironmentProject {
        org, environment, ..
    } = scope
    else {
        return Ok(false);
    };
    let behind = OrgEnvironment {
        org: org.clone(),
        environment: environment.clone(),
    };
    let held = secrets.list_scoped(&behind).await?;
    Ok(held.iter().any(|k| k == key))
}

/// Refuse (403) a repository's value that replaces the org's own for the
/// Environment, or the delete of one, without Administer on the Org: it
/// decides which credential an approved Run of that Environment gets, as a
/// cloud identity there does.
async fn refuse_replacing_the_orgs(
    st: &AppState,
    headers: &HeaderMap,
    secrets: &dyn scarab_secrets::SecretProvider,
    scope: &scarab_secrets::SecretScope,
    key: &str,
) -> Result<(), ApiError> {
    if !replaces_org_environment_secret(secrets, scope, key)
        .await
        .map_err(secret_err)?
    {
        return Ok(());
    }
    let org = rbac_scope(scope.org(), None);
    match authorize_scoped(st, headers, Action::Administer, Some(&org)).await {
        Ok(_) => Ok(()),
        Err(ApiError::Forbidden) => Err(orgs_value_refusal(scope, key)),
        Err(e) => Err(e),
    }
}

/// What somebody who administers the repository of `scope` and not its org is
/// told.
pub(crate) fn orgs_value_refusal(scope: &scarab_secrets::SecretScope, key: &str) -> ApiError {
    ApiError::Denied(format!(
        "`{}` has its own value of `{key}` for Environment `{}`: only an org admin sets, \
         changes or deletes a repository's value in its place",
        scope.org(),
        scope.environment().map_or("", |(_, e)| e),
    ))
}

/// The enabled repositories whose own value of `key` is read before the org's
/// at `scope`, spelled as the registry does; none for a repository's `scope`.
async fn repositories_with_own(
    st: &AppState,
    secrets: &dyn scarab_secrets::SecretProvider,
    scope: &scarab_secrets::SecretScope,
    key: &str,
) -> Result<Vec<String>, String> {
    if scope.project().is_some() {
        return Ok(Vec::new());
    }
    let all = secrets
        .secret_scopes(scope.org())
        .await
        .map_err(|e| e.to_string())?;
    let projects: std::collections::BTreeSet<String> = all
        .iter()
        .filter(|(s, keys)| s.resolution_chain().contains(scope) && keys.iter().any(|k| k == key))
        .filter_map(|(s, _)| s.project().map(scarab_forge::project_name_key))
        .collect();
    let Some(connections) = st.connections.as_deref() else {
        return Ok(projects.into_iter().collect());
    };
    let mut enabled = Vec::with_capacity(projects.len());
    for project in projects {
        let stored = connections.project_named(scope.org(), &project).await;
        enabled.extend(stored.map_err(|e| e.to_string())?);
    }
    Ok(enabled)
}

/// Keep the scope of a changed secret in its `op.completed` event, part by
/// part: the event's target joins them with `/`, and `acme/web/TOKEN` is both
/// the repository `web`'s and the org's for an Environment named `web`.
fn note_scope(guard: &GuardCtx, scope: &scarab_secrets::SecretScope) {
    guard.note_completed(SCOPE_NOTED, scope.scope_key().into());
}

/// The detail of a `secret.put` event that holds its
/// [`scope_key`](scarab_secrets::SecretScope::scope_key).
pub(crate) const SCOPE_NOTED: &str = "secret_scope";

/// Create or overwrite a secret at a scope
///
/// The value is stored
/// envelope-encrypted and is **never** returned by any endpoint. Administering
/// secrets requires the Administer capability. A repository's value for an
/// Environment that the org has its own value of that name for needs it on the
/// Org.
///
/// `repo` is matched ignoring ASCII case: a value for `web-api` is
/// `Web-API`'s, a new one is stored as the Project is spelled, and one the
/// Project already holds under another spelling is overwritten in place. A
/// `repo` that is no Project of the org is refused (409), since no Run
/// would read its value.
///
/// A value of the org that some repositories have their own in front of is
/// stored, and answered with their names (200), since their Runs do not get it.
#[utoipa::path(
    post,
    path = "/v1/secrets",
    request_body = PutSecretRequest,
    responses(
        (status = 200, body = OrgSecretStored, description = "the org's secret stored; the repositories named have a value of their own in front of it"),
        (status = 204, description = "secret stored"),
        (status = 403, description = "no Administer on the scope; or the value replaces the org's own for the Environment, and the caller has no Administer on the org"),
        (status = 404, description = "secrets not configured"),
        (status = 409, description = "a repository that is no Project of the org, or an Environment-scoped secret whose Environment does not exist")
    )
)]
pub(crate) async fn put_secret(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    StrictJson(mut req): StrictJson<PutSecretRequest>,
) -> Result<Response, ApiError> {
    // Authorized on the Project as stored, so a role on it covers any
    // spelling of its name; refused only after that, so a caller with no
    // role there learns nothing about which Projects exist.
    let stored = match req.repo.as_deref() {
        Some(typed) => Some(stored_project(&st, &req.org, typed).await?),
        None => None,
    };
    let rbac_repo = match (&stored, &req.repo) {
        (Some(Some(project)), _) => Some(project.as_str()),
        (_, typed) => typed.as_deref(),
    };
    let scope = rbac_scope(&req.org, rbac_repo);
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    refuse_reserved_secret_org(&req.org)?;
    if let Some(stored) = stored {
        let typed = req.repo.take().unwrap_or_default();
        req.repo = Some(stored.ok_or_else(|| {
            ApiError::Conflict(format!(
                "`{}` has no project `{typed}`; enable its repository on the org's \
                 Repositories page first, or check the name",
                req.org
            ))
        })?);
    }
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;
    if let Some(why) = req.refusal() {
        return Err(ApiError::BadRequest(why));
    }
    let org = req.org.clone();
    let scope = secret_scope(req.org, req.repo, req.environment)?;
    refuse_replacing_the_orgs(&st, &headers, secrets.as_ref(), &scope, &req.name).await?;
    note_scope(&guard, &scope);
    note_org(st.connections.as_deref(), &org).await?;
    // An Environment secret lives only while its Environment does (git-bug
    // 52964b4): no secret under a name with no Environment, which also
    // keeps a write out of a Duplicate's target until the Duplicate has
    // created it. Deleting the Environment is refused while it holds any.
    let write = secrets.put(
        &scope,
        scarab_secrets::Secret {
            key: req.name.clone(),
            value: req.value.into_bytes(),
        },
    );
    while_environment_exists(
        st.environment_governance.as_deref(),
        st.org_environments.as_deref(),
        &scope,
        "setting its secrets",
        async { write.await.map_err(secret_err) },
    )
    .await?;
    // The value is stored, whatever this read answers.
    let own = repositories_with_own(&st, secrets.as_ref(), &scope, &req.name)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "the repositories with a value of their own could not be read");
            Vec::new()
        });
    if own.is_empty() {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let stored = OrgSecretStored {
        repositories_with_own: own,
    };
    Ok(Json(stored).into_response())
}

/// List the secret names at a scope, never the values
#[utoipa::path(
    get,
    path = "/v1/secrets",
    params(
        ("org" = String, Query, description = "owning org"),
        ("repo" = Option<String>, Query, description = "repo (repo/env scope)"),
        ("environment" = Option<String>, Query, description = "environment (env scope)")
    ),
    responses(
        (status = 200, body = SecretListResponse),
        (status = 404, description = "secrets not configured")
    )
)]
pub(crate) async fn list_secrets(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(mut q): Query<SecretScopeQuery>,
) -> Result<Json<SecretListResponse>, ApiError> {
    if let Some(typed) = q.repo.take() {
        q.repo = Some(project_or_typed(&st, &q.org, typed).await?);
    }
    let rscope = rbac_scope(&q.org, q.repo.as_deref());
    authorize_scoped(&st, &headers, Action::Administer, Some(&rscope)).await?;
    refuse_reserved_secret_org(&q.org)?;
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;
    let scope = secret_scope(q.org, q.repo, q.environment)?;
    let names = secrets.list_scoped(&scope).await.map_err(secret_err)?;
    Ok(Json(SecretListResponse { names }))
}

/// Delete a secret at a scope
///
/// Idempotent. A repository's value that stands in
/// front of the org's own for the Environment needs Administer on the Org.
#[utoipa::path(
    delete,
    path = "/v1/secrets",
    params(
        ("org" = String, Query, description = "owning org"),
        ("repo" = Option<String>, Query, description = "repo (repo/env scope)"),
        ("environment" = Option<String>, Query, description = "environment (env scope)"),
        ("name" = String, Query, description = "secret name to delete")
    ),
    responses(
        (status = 204, description = "deleted (idempotent)"),
        (status = 403, description = "no Administer on the scope; or the value replaces the org's own for the Environment, and the caller has no Administer on the org"),
        (status = 404, description = "secrets not configured")
    )
)]
pub(crate) async fn delete_secret(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Query(mut q): Query<SecretScopeQuery>,
) -> Result<StatusCode, ApiError> {
    if let Some(typed) = q.repo.take() {
        q.repo = Some(project_or_typed(&st, &q.org, typed).await?);
    }
    let rscope = rbac_scope(&q.org, q.repo.as_deref());
    authorize_scoped(&st, &headers, Action::Administer, Some(&rscope)).await?;
    refuse_reserved_secret_org(&q.org)?;
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;
    let name = q
        .name
        .clone()
        .filter(|n| !n.is_empty())
        .ok_or_else(|| ApiError::BadRequest("name is required".into()))?;
    let scope = secret_scope(q.org, q.repo, q.environment)?;
    refuse_replacing_the_orgs(&st, &headers, secrets.as_ref(), &scope, &name).await?;
    note_scope(&guard, &scope);
    secrets.delete(&scope, &name).await.map_err(secret_err)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Where the retired per-repo environment writes went (ADR-0071 §10). Said in
/// the 410 body, so a script still calling them learns the replacement from
/// the failure itself.
fn per_repo_environment_writes_gone(org: &str, repo: &str, name: &str) -> ApiError {
    ApiError::Gone(format!(
        "per-repo environments were replaced by org-level Environments (ADR-0071): \
         `{name}` is now the org Environment `/v1/orgs/{org}/environments/{name}`, \
         administered by an org admin (who also decides, via \
         `/v1/orgs/{org}/environments/{name}/eligibility`, whether `{repo}` may deploy there). \
         `{repo}`'s own stricter rules are its project overlay, written at \
         `PUT /v1/orgs/{org}/environments/{name}/projects/{repo}/overlay`; its \
         privileges are an org admin's grant at \
         `/v1/orgs/{org}/environments/{name}/projects/{repo}/privilege-grant`. \
         Read all of it at `GET /v1/repos/{org}/{repo}/environments/{name}`"
    ))
}

/// **Retired** (ADR-0071 §10): per-repo environments were migrated to org-level
/// Environments — each repo's old rules became its tighten-only overlay — and
/// this write would edit a table nothing reads any more. Always 410 with a
/// pointer to the replacement.
#[utoipa::path(put, path = "/v1/repos/{org}/{repo}/environments/{name}", params(("org" = String, Path, description = "repo owner"), ("repo" = String, Path, description = "repo name"), ("name" = String, Path, description = "Environment name")), summary = "Retired: per-repo environments are org-level Environments now", responses((status = 410, description = "gone; the body says where it went")))]
pub(crate) async fn put_environment(
    Path((org, repo, name)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    Err(per_repo_environment_writes_gone(&org, &repo, &name))
}

/// One Environment as this repo's Project sees it (ADR-0071): its baseline,
/// the Project's overlay, the effective rules admission enforces, and the
/// Project's privilege grant. 404 for an Environment that does not exist or
/// that the Project has nothing to do with (not eligible, no overlay, no
/// grant). Read capability.
#[utoipa::path(get, path = "/v1/repos/{org}/{repo}/environments/{name}", params(("org" = String, Path, description = "repo owner"), ("repo" = String, Path, description = "repo name"), ("name" = String, Path, description = "Environment name")), summary = "One environment as this project sees it: baseline, overlay, effective", responses((status = 200, body = crate::api::org_environments::ProjectEnvironmentDto), (status = 404, description = "unknown, or not this project's")))]
pub(crate) async fn get_environment(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo, name)): Path<(String, String, String)>,
) -> Result<Json<crate::api::org_environments::ProjectEnvironmentDto>, ApiError> {
    let scope = rbac_scope(&org, Some(&repo));
    let caller = authorize_scoped_caller(&st, &headers, Action::Read, Some(&scope)).await?;
    let store = st
        .environment_governance
        .as_ref()
        .ok_or(ApiError::NotFound)?;
    let governance = store
        .deploy_governance(&org, &repo, &name)
        .await?
        .filter(|g| g.eligible || g.overlay.is_some() || g.privilege_grant.is_some())
        .ok_or(ApiError::NotFound)?;
    let dto: crate::api::org_environments::ProjectEnvironmentDto = (&governance).into();
    let members = crate::api::org_environments::shows_members(&st, &caller, &org, &dto).await?;
    Ok(Json(st.approvers().shown(&org, dto, members).await))
}

/// The Environments this repo's Project may deploy into or holds an overlay
/// or privilege grant in (ADR-0071), by name, each with its baseline,
/// overlay and effective rules computed server-side. Read capability.
#[utoipa::path(get, path = "/v1/repos/{org}/{repo}/environments", params(("org" = String, Path, description = "repo owner"), ("repo" = String, Path, description = "repo name")), summary = "List the environments a project may deploy into, with their rules", responses((status = 200, body = [crate::api::org_environments::ProjectEnvironmentDto])))]
pub(crate) async fn list_environments(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
) -> Result<Json<Vec<crate::api::org_environments::ProjectEnvironmentDto>>, ApiError> {
    let scope = rbac_scope(&org, Some(&repo));
    let caller = authorize_scoped_caller(&st, &headers, Action::Read, Some(&scope)).await?;
    let store = st
        .environment_governance
        .as_ref()
        .ok_or(ApiError::NotFound)?;
    let governance = store.project_environment_governance(&org, &repo).await?;
    let dtos: Vec<crate::api::org_environments::ProjectEnvironmentDto> =
        governance.iter().map(Into::into).collect();
    let members = crate::api::org_environments::shows_members(&st, &caller, &org, &dtos).await?;
    Ok(Json(st.approvers().shown(&org, dtos, members).await))
}

/// **Retired** (ADR-0071 §10), like [`put_environment`]: always 410 with a
/// pointer. An org Environment is deleted by an org admin; a Project's
/// overlay by its own endpoint.
#[utoipa::path(delete, path = "/v1/repos/{org}/{repo}/environments/{name}", params(("org" = String, Path, description = "repo owner"), ("repo" = String, Path, description = "repo name"), ("name" = String, Path, description = "Environment name")), summary = "Retired: per-repo environments are org-level Environments now", responses((status = 410, description = "gone; the body says where it went")))]
pub(crate) async fn delete_environment(
    Path((org, repo, name)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    Err(per_repo_environment_writes_gone(&org, &repo, &name))
}

/// The secret coverage matrix for a repo (ADR-0037 D, editable since ADR-0060):
/// each key's effective status in the **repo default** column and in each
/// environment column — `set` (a value at exactly that scope), `inherited`
/// (resolves from a broader scope, with `inherited_from` naming which),
/// `silenced` (unset on purpose), or `unset`. Post-inheritance, so a key defined
/// once at repo scope never reads as missing anywhere.
///
/// Names + status only, never values — the same `Administer` capability as
/// listing secrets. This is the read model behind the Project Secrets editor,
/// which writes through the scoped `/v1/secrets` endpoints.
#[utoipa::path(get, path = "/v1/repos/{org}/{repo}/secrets/matrix", params(("org" = String, Path, description = "repo owner"), ("repo" = String, Path, description = "repo name")), summary = "The secret coverage matrix - names + status, never values", responses((status = 200, body = SecretMatrix)))]
pub(crate) async fn secret_matrix(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
) -> Result<Json<SecretMatrix>, ApiError> {
    let repo = project_or_typed(&st, &org, repo).await?;
    let scope = rbac_scope(&org, Some(&repo));
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    // The matrix is a read (and annotation) surface over the same scopes
    // as `/v1/secrets`, so it is held to the same rule (redteam auth-4).
    refuse_reserved_secret_org(&org)?;
    let governance = st
        .environment_governance
        .as_ref()
        .ok_or(ApiError::NotFound)?;
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;

    // The environment columns are the Environments this Project may deploy
    // into, plus any it still holds an overlay or grant in (ADR-0071): every
    // EnvironmentProjectSecretScope its Deploy Runs could resolve, and none
    // of another Project's.
    let env_governance = governance
        .project_environment_governance(&org, &repo)
        .await?;
    // The Environments it may deploy into: the only ones whose org values
    // its Runs can resolve, so the only ones whose org key names it reads.
    let eligible: std::collections::BTreeSet<String> = env_governance
        .iter()
        .filter(|g| g.eligible)
        .map(|g| g.environment.name.clone())
        .collect();
    let env_names: Vec<String> = env_governance
        .into_iter()
        .map(|g| g.environment.name)
        .collect();

    // The two broader scopes, kept apart (not merged as "inherited") so a cell
    // can name where it falls through FROM — the difference between overriding
    // the repo default and overriding an org-wide value.
    let keys_at = |scope: scarab_secrets::SecretScope| async move {
        secrets
            .list_scoped(&scope)
            .await
            .map(|v| v.into_iter().collect::<std::collections::BTreeSet<_>>())
            .map_err(secret_err)
    };
    let org_keys = keys_at(scarab_secrets::SecretScope::Org { org: org.clone() }).await?;
    let repo_keys = keys_at(scarab_secrets::SecretScope::Repo {
        org: org.clone(),
        repo: repo.clone(),
    })
    .await?;

    // Keys defined directly at each environment's scope, and the org's
    // values for each environment (which sit between the two: ahead of the
    // repo default, behind the repo's own value for the environment).
    let mut env_keys: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
        std::collections::BTreeMap::new();
    let mut org_env_keys: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
        std::collections::BTreeMap::new();
    let mut all_keys: std::collections::BTreeSet<String> =
        org_keys.union(&repo_keys).cloned().collect();
    for name in &env_names {
        if eligible.contains(name) {
            let keys = keys_at(scarab_secrets::SecretScope::OrgEnvironment {
                org: org.clone(),
                environment: name.clone(),
            })
            .await?;
            all_keys.extend(keys.iter().cloned());
            org_env_keys.insert(name.clone(), keys);
        }
        let keys = keys_at(scarab_secrets::SecretScope::EnvironmentProject {
            org: org.clone(),
            project: repo.clone(),
            environment: name.clone(),
        })
        .await?;
        all_keys.extend(keys.iter().cloned());
        env_keys.insert(name.clone(), keys);
    }

    // Advisory annotations. A deployment with no coverage store still gets a
    // matrix — it just has nothing marked (the markers are not correctness).
    let mut silenced: std::collections::BTreeSet<(String, String)> =
        std::collections::BTreeSet::new();
    if let Some(store) = st.secret_coverage.as_ref() {
        for (column, key) in store.silenced(&org, &repo).await.map_err(ApiError::from)? {
            silenced.insert((column.unwrap_or_default(), key));
        }
    }
    // A marker on a key that no longer exists anywhere would otherwise be
    // invisible; surface those rows so the annotation can be cleaned up.
    all_keys.extend(silenced.iter().map(|(_, key)| key.clone()));

    let mut columns = vec![REPO_DEFAULT_COLUMN.to_string()];
    columns.extend(env_names.iter().cloned());

    let keys = all_keys
        .into_iter()
        .map(|key| {
            let mut status = std::collections::BTreeMap::new();
            let mut inherited_from = std::collections::BTreeMap::new();
            let mut overrides = std::collections::BTreeMap::new();
            for column in &columns {
                // Where a value sits at *exactly* this column's scope.
                let set_here = if column == REPO_DEFAULT_COLUMN {
                    repo_keys.contains(&key)
                } else {
                    env_keys.get(column).is_some_and(|k| k.contains(&key))
                };
                // The nearest broader scope that also holds the key: what an
                // unset cell falls through to, or what a set cell hides.
                let broader = if column != REPO_DEFAULT_COLUMN
                    && org_env_keys.get(column).is_some_and(|k| k.contains(&key))
                {
                    Some("org_environment")
                } else if column != REPO_DEFAULT_COLUMN && repo_keys.contains(&key) {
                    Some("repo")
                } else if org_keys.contains(&key) {
                    Some("org")
                } else {
                    None
                };
                let from = if set_here { None } else { broader };
                let s = match (set_here, from) {
                    (true, _) => {
                        if let Some(hidden) = broader {
                            overrides.insert(column.clone(), hidden.to_string());
                        }
                        "set"
                    }
                    (false, Some(origin)) => {
                        inherited_from.insert(column.clone(), origin.to_string());
                        "inherited"
                    }
                    // Only a genuinely empty cell can be silenced.
                    (false, None) if silenced.contains(&(column.clone(), key.clone())) => {
                        "silenced"
                    }
                    (false, None) => "unset",
                };
                status.insert(column.clone(), s.to_string());
            }
            SecretMatrixRow {
                key,
                status,
                inherited_from,
                overrides,
            }
        })
        .collect();

    Ok(Json(SecretMatrix {
        columns,
        environments: env_names,
        keys,
    }))
}

/// The org's secret list (Org Settings › Secrets): each key the org sets,
/// in the **org default** column and in a column per org Environment —
/// `set` (a value at exactly that scope), `inherited` (an Environment column
/// falling through to the org default) or `unset` — and, per column, the
/// repositories that set their own value in front of it: their repository
/// default in front of the org default, their value for an Environment in
/// front of the org's value for it. An Environment column that falls to the
/// org default names both kinds: there a repository default wins too.
///
/// Names + status only, never values; `Administer` on the org, like
/// listing its secrets.
#[utoipa::path(get, path = "/v1/orgs/{org}/secrets/matrix", params(("org" = String, Path, description = "org")), summary = "The org's secret list - names + status, never values", responses((status = 200, body = OrgSecretMatrix), (status = 404, description = "secrets not configured")))]
pub(crate) async fn org_secret_matrix(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<OrgSecretMatrix>, ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    refuse_reserved_secret_org(&org)?;
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;
    let mut env_names: Vec<String> = match st.org_environments.as_ref() {
        Some(store) => store
            .list_org_environments(&org)
            .await?
            .into_iter()
            .map(|e| e.name)
            .collect(),
        None => Vec::new(),
    };
    env_names.sort();

    type Keys = std::collections::BTreeSet<String>;
    // One read for the whole org: its own keys, its keys for each
    // Environment, and the repositories' own values by the column they
    // stand in front of (a repository default by the org default's column,
    // a value for an Environment by that Environment's).
    let mut org_keys = Keys::new();
    let mut org_env_keys: std::collections::BTreeMap<String, Keys> = env_names
        .iter()
        .map(|name| (name.clone(), Keys::new()))
        .collect();
    let mut own: std::collections::BTreeMap<(String, String), Vec<String>> = Default::default();
    // A repository is named as the registry spells it: a value stored for
    // `web-api` is `Web-API`'s.
    let mut spelled: std::collections::BTreeMap<String, String> = Default::default();
    for (scope, keys) in secrets.secret_scopes(&org).await.map_err(secret_err)? {
        use scarab_secrets::SecretScope;
        let (column, project) = match scope {
            SecretScope::Org { .. } => {
                org_keys.extend(keys);
                continue;
            }
            SecretScope::OrgEnvironment { environment, .. } => {
                // A value left under an Environment that no longer exists
                // has no column.
                if let Some(column) = org_env_keys.get_mut(&environment) {
                    column.extend(keys);
                }
                continue;
            }
            SecretScope::Repo { repo, .. } => (REPO_DEFAULT_COLUMN.to_string(), repo),
            SecretScope::EnvironmentProject {
                project,
                environment,
                ..
            } if org_env_keys.contains_key(&environment) => (environment, project),
            SecretScope::EnvironmentProject { .. } => continue,
        };
        let project = match spelled.get(&project) {
            Some(project) => project.clone(),
            None => {
                let stored = project_or_typed(&st, &org, project.clone()).await?;
                spelled.insert(project, stored.clone());
                stored
            }
        };
        for key in keys {
            own.entry((column.clone(), key))
                .or_default()
                .push(project.clone());
        }
    }

    // A key appears when the org sets it somewhere; a key only repositories
    // set is theirs, listed on their own Secrets tabs.
    let mut all_keys: Keys = org_keys.clone();
    for keys in org_env_keys.values() {
        all_keys.extend(keys.iter().cloned());
    }
    let mut columns = vec![REPO_DEFAULT_COLUMN.to_string()];
    columns.extend(env_names.iter().cloned());
    let keys = all_keys
        .into_iter()
        .map(|key| {
            let mut status = std::collections::BTreeMap::new();
            let mut repos_with_own = std::collections::BTreeMap::new();
            for column in &columns {
                let set_here = if column == REPO_DEFAULT_COLUMN {
                    org_keys.contains(&key)
                } else {
                    org_env_keys.get(column).is_some_and(|k| k.contains(&key))
                };
                let s = if set_here {
                    "set"
                } else if column != REPO_DEFAULT_COLUMN && org_keys.contains(&key) {
                    "inherited"
                } else {
                    "unset"
                };
                status.insert(column.clone(), s.to_string());
                let mut repos: Vec<String> = own
                    .get(&(column.clone(), key.clone()))
                    .cloned()
                    .unwrap_or_default();
                // An Environment column that falls to the org default has a
                // repository default in front of it too, wherever the
                // repository sets one.
                if s == "inherited" {
                    if let Some(defaults) = own.get(&(REPO_DEFAULT_COLUMN.to_string(), key.clone()))
                    {
                        repos.extend(defaults.iter().cloned());
                    }
                }
                if !repos.is_empty() {
                    repos.sort();
                    repos.dedup();
                    repos_with_own.insert(column.clone(), repos);
                }
            }
            OrgSecretMatrixRow {
                key,
                status,
                repos_with_own,
            }
        })
        .collect();
    Ok(Json(OrgSecretMatrix {
        columns,
        environments: env_names,
        keys,
    }))
}

/// Mark a coverage cell as **intentionally unset** (ADR-0037 D). Purely
/// advisory: it silences one cell of the matrix and has no effect on secret
/// resolution, admission, or any run. Idempotent. `Administer`, like the rest of
/// the secret surface.
#[utoipa::path(
    put,
    path = "/v1/repos/{org}/{repo}/secrets/matrix/silenced",
    summary = "Mark a coverage cell intentionally unset (advisory)",
    params(
        ("org" = String, Path, description = "repo owner"),
        ("repo" = String, Path, description = "repo name")
    ),
    request_body = SilenceCellRequest,
    responses(
        (status = 204, description = "marked (idempotent)"),
        (status = 404, description = "coverage annotations not configured")
    )
)]
pub(crate) async fn silence_secret_cell(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    StrictJson(req): StrictJson<SilenceCellRequest>,
) -> Result<StatusCode, ApiError> {
    let repo = project_or_typed(&st, &org, repo).await?;
    let scope = rbac_scope(&org, Some(&repo));
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    // The matrix is a read (and annotation) surface over the same scopes
    // as `/v1/secrets`, so it is held to the same rule (redteam auth-4).
    refuse_reserved_secret_org(&org)?;
    let store = st.secret_coverage.as_ref().ok_or(ApiError::NotFound)?;
    check_cell(&req)?;
    let marked = store
        .silence(&org, &repo, coverage_column(&req.environment), &req.key)
        .await
        .map_err(ApiError::from)?;
    guard.name_target(&cell_name(&req));
    if !marked {
        guard.unchanged("the cell is marked already");
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Drop an "intentionally unset" marker (ADR-0037 D). Idempotent.
#[utoipa::path(
    delete,
    path = "/v1/repos/{org}/{repo}/secrets/matrix/silenced",
    summary = "Drop an intentionally-unset marker (advisory)",
    params(
        ("org" = String, Path, description = "repo owner"),
        ("repo" = String, Path, description = "repo name"),
        ("key" = String, Query, description = "secret key"),
        ("environment" = Option<String>, Query, description = "environment column; omitted = the repo default")
    ),
    responses(
        (status = 204, description = "cleared (idempotent)"),
        (status = 404, description = "coverage annotations not configured")
    )
)]
pub(crate) async fn unsilence_secret_cell(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    Query(q): Query<SilenceCellRequest>,
) -> Result<StatusCode, ApiError> {
    let repo = project_or_typed(&st, &org, repo).await?;
    let scope = rbac_scope(&org, Some(&repo));
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    // The matrix is a read (and annotation) surface over the same scopes
    // as `/v1/secrets`, so it is held to the same rule (redteam auth-4).
    refuse_reserved_secret_org(&org)?;
    let store = st.secret_coverage.as_ref().ok_or(ApiError::NotFound)?;
    // No cap on the names here: a marker from before the cap can go.
    if q.key.is_empty() {
        return Err(ApiError::BadRequest("key is required".into()));
    }
    let cleared = store
        .unsilence(&org, &repo, coverage_column(&q.environment), &q.key)
        .await
        .map_err(ApiError::from)?;
    guard.name_target(&cell_name(&q));
    if !cleared {
        guard.unchanged("the cell has no marker");
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The most bytes of a coverage cell's key, and of its environment: the
/// marker and the security event that names it keep both.
const MAX_CELL_NAME_BYTES: usize = 256;

/// Refuse to silence a cell that names no key, or whose names are too long
/// to keep.
fn check_cell(cell: &SilenceCellRequest) -> Result<(), ApiError> {
    if cell.key.is_empty() {
        return Err(ApiError::BadRequest("key is required".into()));
    }
    let environment = cell.environment.as_deref().unwrap_or_default();
    if cell.key.len() > MAX_CELL_NAME_BYTES || environment.len() > MAX_CELL_NAME_BYTES {
        return Err(ApiError::BadRequest(format!(
            "a key and an environment have at most {MAX_CELL_NAME_BYTES} bytes each"
        )));
    }
    Ok(())
}

/// The cell in the guard's record: `<environment>/<key>`, or the key alone
/// for the repo-default column.
fn cell_name(cell: &SilenceCellRequest) -> String {
    match coverage_column(&cell.environment) {
        Some(environment) => format!("{environment}/{}", cell.key),
        None => cell.key.clone(),
    }
}

/// An optional environment name as a coverage column: `None` (or an empty
/// string, which no environment can be named) is the repo-default column.
fn coverage_column(environment: &Option<String>) -> scarab_project::CoverageColumn<'_> {
    environment.as_deref().filter(|e| !e.is_empty())
}
