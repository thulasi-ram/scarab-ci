//! Deleting an org Environment: what still holds it (secrets, cloud
//! identities, overlays, grants, policies), the refusal that names them,
//! the delete itself, and the secrets an earlier delete left behind.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use scarab_engine::DbError;
use scarab_identity::Action;
use scarab_project::{EnvironmentGovernanceStore, EnvironmentNameClaim};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::authorize_scoped;
use crate::base::error::ApiError;
use crate::base::orgs::rbac_scope;
use crate::govern::state::GovernState;
use crate::step_up::GuardCtx;

use crate::api::org_environments::duplicate::environment_secret_keys;
use crate::api::org_environments::governance::project_or_typed;
use crate::api::org_environments::maintainers::maintainer_handles;
use crate::api::org_environments::release_claim;

/// `DELETE /v1/orgs/{org}/environments/{env}?cascade=true`. Another
/// parameter is 400, naming it: a misspelt `cascade` would be a plain
/// delete.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct DeleteOrgEnvironmentQuery {
    /// `true`: delete every Project's overlay, privilege grant, secret and
    /// cloud identity in the Environment with it. Without it a delete is refused (409)
    /// while any exists, and the refusal lists them.
    #[serde(default)]
    pub cascade: bool,
}

/// One Project's secrets in an Environment, by key. Never a value.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct EnvironmentProjectSecretKeysDto {
    pub project: String,
    pub keys: Vec<String>,
}

/// A cloud identity defined at one of an Environment's scopes.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct EnvironmentCloudIdentityDto {
    pub id: String,
    pub name: String,
    /// The Project of an Environment+Project identity; `null` for the org's
    /// own.
    pub project: Option<String>,
}

/// Why a plain delete was refused (409): what the Environment still holds.
/// `?cascade=true` deletes all of it with the Environment.
#[derive(Debug, Serialize, ToSchema)]
pub struct EnvironmentDeleteBlockersDto {
    /// `environment_in_use`.
    pub code: String,
    pub message: String,
    pub overlay_count: usize,
    pub privilege_grant_count: usize,
    /// Secret keys, across every Project.
    pub secret_count: usize,
    /// Projects holding an overlay in it.
    pub overlays: Vec<String>,
    /// Projects holding a privilege grant in it.
    pub privilege_grants: Vec<String>,
    /// Its EnvironmentProjectSecretScope secrets, by Project.
    pub secrets: Vec<EnvironmentProjectSecretKeysDto>,
    /// The org's own values for it (every Project's), by key.
    pub org_secrets: Vec<String>,
    pub cloud_identity_count: usize,
    /// The cloud identities defined at its scopes, the org's and each
    /// Project's.
    pub cloud_identities: Vec<EnvironmentCloudIdentityDto>,
}

/// What hangs off an Environment: the Projects holding an overlay or a
/// privilege grant in it, its secrets by Project, and its cloud identities.
#[derive(Debug, Default)]
struct EnvironmentHoldings {
    overlays: Vec<String>,
    privilege_grants: Vec<String>,
    secrets: Vec<EnvironmentProjectSecretKeysDto>,
    org_secrets: Vec<String>,
    cloud_identities: Vec<scarab_cloud_identity::CloudIdentity>,
}

impl EnvironmentHoldings {
    fn secret_count(&self) -> usize {
        self.secrets.iter().map(|s| s.keys.len()).sum::<usize>() + self.org_secrets.len()
    }

    fn is_empty(&self) -> bool {
        self.overlays.is_empty()
            && self.privilege_grants.is_empty()
            && self.secret_count() == 0
            && self.cloud_identities.is_empty()
    }

    fn cloud_identity_dtos(&self) -> Vec<EnvironmentCloudIdentityDto> {
        self.cloud_identities
            .iter()
            .map(|i| EnvironmentCloudIdentityDto {
                id: i.id.to_string(),
                name: i.name.to_string(),
                project: i.scope.project().map(str::to_string),
            })
            .collect()
    }

    fn blockers(self, env: &str) -> EnvironmentDeleteBlockersDto {
        let count = |n: usize, one: &str, many: &str| match n {
            1 => format!("1 {one}"),
            n => format!("{n} {many}"),
        };
        let secret_count = self.secret_count();
        let cloud_identities = self.cloud_identity_dtos();
        EnvironmentDeleteBlockersDto {
            code: "environment_in_use".into(),
            message: format!(
                "environment `{env}` still has {}, {}, {} and {}: delete them first, or \
                 delete them with the environment (`?cascade=true`)",
                count(self.overlays.len(), "project overlay", "project overlays"),
                count(
                    self.privilege_grants.len(),
                    "privilege grant",
                    "privilege grants"
                ),
                count(secret_count, "secret", "secrets"),
                count(
                    self.cloud_identities.len(),
                    "cloud identity",
                    "cloud identities"
                ),
            ),
            overlay_count: self.overlays.len(),
            privilege_grant_count: self.privilege_grants.len(),
            secret_count,
            overlays: self.overlays,
            privilege_grants: self.privilege_grants,
            secrets: self.secrets,
            org_secrets: self.org_secrets,
            cloud_identity_count: cloud_identities.len(),
            cloud_identities,
        }
    }
}

/// Read what hangs off `env`. Fails closed: a secret store that cannot say
/// which secrets the Environment holds stops the delete (409).
async fn environment_holdings(
    st: &GovernState,
    governance: Option<&dyn EnvironmentGovernanceStore>,
    org: &str,
    env: &str,
) -> Result<EnvironmentHoldings, ApiError> {
    let mut holdings = EnvironmentHoldings::default();
    if let Some(governance) = governance {
        for record in governance.environment_projects(org, env).await? {
            if record.overlay.is_some() {
                holdings.overlays.push(record.project.clone());
            }
            if record.privilege_grant.is_some() {
                holdings.privilege_grants.push(record.project);
            }
        }
    }
    if let Some(secrets) = st.secrets.as_deref() {
        let cannot_check = |e: scarab_secrets::SecretError| {
            tracing::error!(%org, environment = %env, error = %e, "an Environment's secrets could not be listed");
            ApiError::Conflict(format!(
                "cannot check environment `{env}` for secrets, so it is not deleted. An \
                 operator finds the error in the server's log"
            ))
        };
        let (org_keys, projects) =
            environment_secret_keys(st, secrets, org, env, cannot_check).await?;
        holdings.secrets = projects
            .into_iter()
            .map(|(project, keys)| EnvironmentProjectSecretKeysDto { project, keys })
            .collect();
        holdings.org_secrets = org_keys;
    }
    if let Some(store) = st.cloud_identities.as_deref() {
        holdings.cloud_identities = store
            .cloud_identities_of(org)
            .await
            .map_err(|e| {
                tracing::error!(%org, environment = %env, error = %e, "an Environment's cloud identities could not be listed");
                ApiError::Conflict(format!(
                    "cannot check environment `{env}` for cloud identities, so it is not \
                     deleted. An operator finds the error in the server's log"
                ))
            })?
            .into_iter()
            .filter(|i| i.scope.environment().is_some_and(|(_, e)| e == env))
            .collect();
    }
    Ok(holdings)
}

/// Delete an Environment and its eligibility. Administer on the Org, and a
/// step-up (it is irreversible destruction, as deleting a secret is).
///
/// Refused (409) while any Project holds an overlay or privilege grant in
/// it (those are never dropped as a side effect), and while
/// any Project holds a secret in it (git-bug 52964b4): a secret never
/// outlives its Environment, and is never dropped as a side effect either.
/// A cloud identity at one of its scopes holds it the same way. The
/// refusal's JSON body lists them, with a count per kind.
///
/// With `?cascade=true` the admin asks for them to go too (git-bug
/// a144fb1): every Project's overlay and privilege grant, deleted with the
/// Environment and its eligibility in one transaction, and the
/// Environment's secrets and cloud identities. Their stores cannot share
/// that transaction, so they are deleted first, under the Environment's
/// name claim (no secret or identity write into the Environment can land
/// meanwhile). If a secret
/// delete or the transaction fails, the Environment stays, and a retry
/// deletes what is left. What was deleted, by name, is recorded on the
/// operation's `op.completed` event in the OrgSecurityEventLog.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/environments/{env}",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        DeleteOrgEnvironmentQuery
    ),
    summary = "Delete an org Environment, with its overlays, grants, secrets and cloud identities when asked",
    responses(
        (status = 204, description = "deleted"),
        (status = 403, description = "not an org admin, or no step-up"),
        (status = 404, description = "no such Environment, or not configured"),
        (status = 409, body = EnvironmentDeleteBlockersDto, description = "project overlays, grants, secrets or cloud identities still pin the Environment (JSON, without `cascade`); or, as text, it is being changed, its secrets cannot be listed, or the Helm chart owns it")
    )
)]
pub(crate) async fn delete_org_environment(
    State(st): State<GovernState>,
    guard: Option<Extension<GuardCtx>>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
    Query(query): Query<DeleteOrgEnvironmentQuery>,
) -> Result<Response, ApiError> {
    let mut claim = None;
    let guard = guard.map(|Extension(g)| g);
    let answer =
        delete_org_environment_holding(st, guard, headers, org, env, query, &mut claim).await;
    release_claim(claim).await;
    answer
}

/// [`delete_org_environment`], keeping the claim it takes in `claim` for
/// the caller to release.
async fn delete_org_environment_holding(
    st: GovernState,
    guard: Option<GuardCtx>,
    headers: HeaderMap,
    org: String,
    env: String,
    query: DeleteOrgEnvironmentQuery,
    claim: &mut Option<EnvironmentNameClaim>,
) -> Result<Response, ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let store = st.org_environments.as_ref().ok_or(ApiError::NotFound)?;
    // Held through the checks and the delete: a secret write into this
    // Environment takes the same claim, so it cannot land between the two
    // (git-bug 1a81c63).
    *claim = match st.environment_governance.as_deref() {
        Some(governance) => Some(
            governance
                .claim_environment_name(&org, &env)
                .await?
                .ok_or_else(|| {
                    ApiError::Conflict(format!(
                        "environment `{env}` is being changed (created, duplicated or a \
                         secret written); try again"
                    ))
                })?,
        ),
        None => None,
    };
    // Under the claim, which the chart's apply takes too: no secret goes
    // from an Environment that then stays.
    super::chart(&st).refuse_environment(&org, &env).await?;
    // The maintainers go with it, so its event says who they were.
    let maintainers = maintainer_handles(&st, &org, &env).await?;
    if let (Some(guard), false) = (&guard, maintainers.is_empty()) {
        guard.note_completed("maintainers", maintainers.into());
    }
    let governance = st.environment_governance.as_deref();
    let holdings = environment_holdings(&st, governance, &org, &env).await?;

    if !query.cascade {
        if !holdings.is_empty() {
            return Ok((StatusCode::CONFLICT, Json(holdings.blockers(&env))).into_response());
        }
        return if store.delete_org_environment(&org, &env).await? {
            Ok(StatusCode::NO_CONTENT.into_response())
        } else {
            Err(ApiError::NotFound)
        };
    }

    let governance = governance.ok_or(ApiError::NotFound)?;
    // A name with no Environment is 404 before anything goes (flow audit
    // 0.18.0 L13): secrets and cloud identities left under it are orphans,
    // listed and deleted one by one, never by a cascade that then finds no
    // Environment. The name claim keeps one from being created meanwhile.
    if store.get_org_environment(&org, &env).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    // Secrets first: the secret store cannot join the transaction below.
    if let Some(secrets) = st.secrets.as_deref() {
        for held in &holdings.secrets {
            let scope = scarab_secrets::SecretScope::EnvironmentProject {
                org: org.clone(),
                project: held.project.clone(),
                environment: env.clone(),
            };
            for key in &held.keys {
                secrets.delete(&scope, key).await.map_err(|e| {
                    ApiError::Db(DbError::Other(format!(
                        "could not delete secret `{key}` of project `{}`, so environment \
                         `{env}` was not deleted; retry to delete what is left: {e}",
                        held.project
                    )))
                })?;
            }
        }
        let scope = scarab_secrets::SecretScope::OrgEnvironment {
            org: org.clone(),
            environment: env.clone(),
        };
        for key in &holdings.org_secrets {
            secrets.delete(&scope, key).await.map_err(|e| {
                ApiError::Db(DbError::Other(format!(
                    "could not delete the org's secret `{key}`, so environment `{env}` was not \
                     deleted; retry to delete what is left: {e}"
                )))
            })?;
        }
    }
    if let Some(store) = st.cloud_identities.as_deref() {
        for held in &holdings.cloud_identities {
            store
                .delete_cloud_identity(&org, &held.id)
                .await
                .map_err(|e| {
                    ApiError::Db(DbError::Other(format!(
                    "could not delete cloud identity `{}` ({}), so environment `{env}` was not \
                     deleted; retry to delete what is left: {e}",
                    held.name, held.id
                )))
                })?;
        }
    }
    let deleted = governance
        .delete_environment_cascade(&org, &env)
        .await?
        .ok_or(ApiError::NotFound)?;
    let secret_count = holdings.secret_count();
    tracing::info!(
        org = %org,
        environment = %env,
        overlays = deleted.overlays.len(),
        privilege_grants = deleted.privilege_grants.len(),
        secrets = secret_count,
        cloud_identities = holdings.cloud_identities.len(),
        "environment deleted with its overlays, privilege grants, secrets and cloud identities"
    );
    if let Some(guard) = guard {
        guard.note_completed(
            "deleted",
            serde_json::json!({
                "cascade": true,
                "overlay_count": deleted.overlays.len(),
                "privilege_grant_count": deleted.privilege_grants.len(),
                "secret_count": secret_count,
                "overlays": deleted.overlays,
                "privilege_grants": deleted.privilege_grants,
                "secrets": holdings.secrets,
                "org_secrets": holdings.org_secrets,
                "cloud_identity_count": holdings.cloud_identities.len(),
                "cloud_identities": holdings.cloud_identity_dtos(),
            }),
        );
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Secrets one Project, or the org, holds under an Environment name that has
/// no Environment. Names only, never values.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrphanedSecretsDto {
    pub environment: String,
    /// The Project holding them, spelled as the org's repository is; for a
    /// repository that is no Project of the org, the stored spelling first
    /// in byte order. `null` for the org's own values for the Environment.
    pub project: Option<String>,
    pub keys: Vec<String>,
}

/// List the secrets left under Environment names that no longer exist
/// (git-bug 52964b4): written before an Environment had to exist, or left
/// when one was deleted before deleting refused. The org's own values for
/// such a name come first (`project` null), then each Project's, by the
/// name shown and the Environment. Names only. Delete each with
/// `DELETE /v1/secrets`. Administer on the Org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/secrets/orphaned",
    params(("org" = String, Path, description = "org")),
    summary = "Secrets under Environment names that no longer exist",
    responses(
        (status = 200, body = Vec<OrphanedSecretsDto>),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "secrets or Environments not configured")
    )
)]
pub(crate) async fn list_orphaned_secrets(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<OrphanedSecretsDto>>, ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;
    let store = st.org_environments.as_ref().ok_or(ApiError::NotFound)?;
    let live: std::collections::BTreeSet<String> = store
        .list_org_environments(&org)
        .await?
        .into_iter()
        .map(|e| e.name)
        .collect();
    // A Project's values may be stored under several spellings of its
    // name; the store lists them once, under the spelling first in byte
    // order, which the registry's spelling replaces.
    let mut out = Vec::new();
    for (scope, keys) in secrets
        .secret_scopes(&org)
        .await
        .map_err(crate::base::orgs::secret_err)?
    {
        let (environment, project) = match scope {
            scarab_secrets::SecretScope::OrgEnvironment { environment, .. } => (environment, None),
            scarab_secrets::SecretScope::EnvironmentProject {
                project,
                environment,
                ..
            } => (environment, Some(project)),
            scarab_secrets::SecretScope::Org { .. } | scarab_secrets::SecretScope::Repo { .. } => {
                continue
            }
        };
        if live.contains(&environment) {
            continue;
        }
        let project = match project {
            Some(stored) => Some(project_or_typed(&st, &org, stored).await?),
            None => None,
        };
        out.push(OrphanedSecretsDto {
            environment,
            project,
            keys,
        });
    }
    // The org's own values first, by Environment; then each Project's, by
    // the name shown and the Environment.
    out.sort_by(|a, b| (&a.project, &a.environment).cmp(&(&b.project, &b.environment)));
    Ok(Json(out))
}
