//! Duplicating an org Environment under a new name: what is copied (rules,
//! overlays, grants, secrets, policies), what is not and why, and undoing
//! the copied secrets when the duplicate fails.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use scarab_engine::DbError;
use scarab_identity::Action;
use scarab_project::{
    EnvironmentNameClaim, NewOrgEnvironmentName, OrgEnvironmentDisplayName, OrgEnvironmentError,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::org_environments::governance::project_or_typed;
use crate::auth::authorize_scoped;
use crate::base::error::{ApiError, BodyRules, StrictJson};
use crate::base::orgs::rbac_scope;
use crate::govern::state::GovernState;

use crate::api::org_environments::governance::{governance_store, stored_environment};
use crate::api::org_environments::maintainers::maintainer_handles;
use crate::api::org_environments::release_claim;
use crate::api::org_environments::OrgEnvironmentDto;

// ---------------------------------------------------------------------------
// Duplicate (git-bug d002a0c).
// ---------------------------------------------------------------------------

/// `POST /v1/orgs/{org}/environments/{env}/duplicate`: the new
/// Environment's name and, optionally, its display name.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DuplicateOrgEnvironmentRequest {
    /// The new Environment's name: the key its pipelines will name. The
    /// name rule of a created Environment applies.
    pub name: String,
    /// Omitted, empty or blank: what the old Environment shows, plus
    /// " (copy)".
    #[serde(default)]
    pub display_name: Option<String>,
}

/// The name rule the handler applies before it reads any store, so the
/// step-up guard refuses a bad name before it asks for a passkey. The
/// display name's rule needs the old Environment, so the handler alone
/// applies it.
impl BodyRules for DuplicateOrgEnvironmentRequest {
    fn refusal(&self) -> Option<String> {
        match NewOrgEnvironmentName::parse(&self.name) {
            Ok(_) => None,
            Err(OrgEnvironmentError::Invalid(why)) => Some(why),
            Err(e) => Some(e.to_string()),
        }
    }
}

/// One Project's secrets the duplicate copied, by key. Never a value.
#[derive(Debug, Serialize, ToSchema)]
pub struct DuplicatedSecretsDto {
    pub project: String,
    pub keys: Vec<String>,
}

/// What a duplicate copied.
#[derive(Debug, Serialize, ToSchema)]
pub struct DuplicateCopiedDto {
    /// Projects whose overlay was copied.
    pub overlays: Vec<String>,
    /// Projects whose privilege grant was copied.
    pub privilege_grants: Vec<String>,
    /// The EnvironmentProjectSecretScope secrets copied, with their values.
    pub secrets: Vec<DuplicatedSecretsDto>,
    /// The org's own values for the Environment copied, by key.
    pub org_secrets: Vec<String>,
}

/// A Policy a duplicate did not change: its `match.environments` selects
/// the old Environment and none of its patterns selects the new one.
#[derive(Debug, Serialize, ToSchema)]
pub struct DuplicatePolicyDto {
    pub id: String,
    pub name: String,
    /// The Project it is attached to; `null` for an org Policy.
    pub project: Option<String>,
    /// Its `match.environments`.
    pub environments: Vec<String>,
}

/// What a duplicate left for an admin to do by hand.
#[derive(Debug, Serialize, ToSchema)]
pub struct DuplicateNotCopiedDto {
    /// Policies that apply to the old Environment and not to the new one.
    pub policies: Vec<DuplicatePolicyDto>,
    /// Projects whose Runs named the old Environment (from Run history):
    /// their Pipeline YAML names it, and runs in the new one only once it is
    /// changed.
    pub projects_with_runs: Vec<String>,
    /// The id of the old Environment, which its Steps' cloud identity
    /// credentials name.
    pub old_environment_id: String,
    /// The id of the new Environment: a cloud trust rule that pins
    /// `old_environment_id` must also accept this one, and name the cloud
    /// identities defined for the new Environment, before a Run here can
    /// assume its role. Cloud identities are not copied.
    pub new_environment_id: String,
    /// Other things the copy does not carry, one sentence each.
    pub notes: Vec<String>,
}

/// The answer to a duplicate: the new Environment, what was copied and the
/// checklist of what was not.
#[derive(Debug, Serialize, ToSchema)]
pub struct DuplicateOrgEnvironmentResponse {
    pub environment: OrgEnvironmentDto,
    pub copied: DuplicateCopiedDto,
    pub not_copied: DuplicateNotCopiedDto,
}

/// Whether a Duplicate copies the secrets of a scope. The match lists every
/// [`scarab_secrets::SecretScope`], so a new scope (an org-wide Environment
/// scope, say) does not compile here until someone decides whether a
/// Duplicate copies it, and [`environment_secrets`] reads it.
fn copied_by_duplicate(scope: &scarab_secrets::SecretScope) -> bool {
    match scope {
        scarab_secrets::SecretScope::EnvironmentProject { .. }
        | scarab_secrets::SecretScope::OrgEnvironment { .. } => true,
        scarab_secrets::SecretScope::Org { .. } | scarab_secrets::SecretScope::Repo { .. } => false,
    }
}

/// The secret scope of `env` for one Project, or for the org (`None`).
fn environment_scope(org: &str, project: Option<&str>, env: &str) -> scarab_secrets::SecretScope {
    match project {
        Some(project) => scarab_secrets::SecretScope::EnvironmentProject {
            org: org.to_string(),
            project: project.to_string(),
            environment: env.to_string(),
        },
        None => scarab_secrets::SecretScope::OrgEnvironment {
            org: org.to_string(),
            environment: env.to_string(),
        },
    }
}

/// The keys of every secret of `env`: the org's own, then each Project's
/// with the Project's name, by Project. Keys are sorted, and a Project is
/// listed only when it holds one.
///
/// A Project is named as the org's repository is spelled: the store lists
/// values kept under several spellings of one name once, under the
/// spelling first in byte order, which this replaces. A repository that is
/// no Project of the org keeps that stored spelling. A secret store that
/// cannot list its scopes answers `unreadable` of its error.
pub(super) async fn environment_secret_keys(
    st: &GovernState,
    secrets: &dyn scarab_secrets::SecretProvider,
    org: &str,
    env: &str,
    unreadable: impl FnOnce(scarab_secrets::SecretError) -> ApiError,
) -> Result<(Vec<String>, Vec<(String, Vec<String>)>), ApiError> {
    let mut org_keys = Vec::new();
    let mut projects = Vec::new();
    for (scope, keys) in secrets.secret_scopes(org).await.map_err(unreadable)? {
        match scope {
            scarab_secrets::SecretScope::OrgEnvironment { environment, .. }
                if environment == env =>
            {
                org_keys = keys
            }
            scarab_secrets::SecretScope::EnvironmentProject {
                project,
                environment,
                ..
            } if environment == env => {
                projects.push((project_or_typed(st, org, project).await?, keys))
            }
            _ => {}
        }
    }
    projects.sort();
    Ok((org_keys, projects))
}

/// Refuse (409) a new Environment named `name` while secrets of an earlier
/// Environment of that name are left: the org's own or any Project's. A new
/// Environment would otherwise take them over, and Runs in it would get
/// values nobody set for it. Called under the name's claim, by a create and
/// by a Duplicate.
pub(super) async fn refuse_leftover_secrets(
    st: &GovernState,
    secrets: &dyn scarab_secrets::SecretProvider,
    org: &str,
    name: &str,
) -> Result<(), ApiError> {
    let (org_left, left) =
        environment_secret_keys(st, secrets, org, name, crate::base::orgs::secret_err).await?;
    if !left.is_empty() {
        let projects: Vec<String> = left.into_iter().map(|(project, _)| project).collect();
        return Err(ApiError::Conflict(format!(
            "secrets for environment `{name}` already exist (projects: {}), left from an \
             earlier environment of that name; delete them first",
            projects.join(", ")
        )));
    }
    if !org_left.is_empty() {
        return Err(ApiError::Conflict(format!(
            "the org's secrets for environment `{name}` already exist (keys: {}), left from \
             an earlier environment of that name; delete them first",
            org_left.join(", ")
        )));
    }
    Ok(())
}

/// Every secret of `env`, value included: the org's own (`None`) first,
/// then each Project's, by key.
async fn environment_secrets(
    st: &GovernState,
    secrets: &dyn scarab_secrets::SecretProvider,
    org: &str,
    env: &str,
) -> Result<Vec<(Option<String>, scarab_secrets::Secret)>, ApiError> {
    let (org_keys, projects) =
        environment_secret_keys(st, secrets, org, env, crate::base::orgs::secret_err).await?;
    let mut out = Vec::new();
    let held = std::iter::once((None, org_keys))
        .chain(projects.into_iter().map(|(p, keys)| (Some(p), keys)));
    for (project, keys) in held {
        let scope = environment_scope(org, project.as_deref(), env);
        debug_assert!(copied_by_duplicate(&scope));
        for key in keys {
            let secret = secrets
                .get(&scope, &key)
                .await
                .map_err(crate::base::orgs::secret_err)?;
            out.push((project.clone(), secret));
        }
    }
    Ok(out)
}

/// Delete what a failed duplicate wrote to the secret store. Best effort:
/// a key that cannot be deleted is logged by name, never by value.
async fn remove_copied_secrets(
    secrets: &dyn scarab_secrets::SecretProvider,
    written: &[scarab_secrets::SecretScope],
    keys: &[String],
) {
    for (scope, key) in written.iter().zip(keys) {
        if let Err(e) = secrets.delete(scope, key).await {
            tracing::error!(
                scope = ?scope,
                key = %key,
                "duplicate environment: could not remove a copied secret after a failure: {e}"
            );
        }
    }
}

/// Create a new Environment as a copy of `env`: its description, baseline
/// protection rules, eligibility, every Project's overlay and privilege
/// grant, and its secrets with their values: the org's own for it and each
/// Project's.
/// Administer on the Org, and a step-up (an open window is enough): it
/// copies secrets and who may deploy.
///
/// Not copied, and listed in the answer: Policies that select the old
/// Environment and not the new one, the Projects whose Pipelines name the
/// old one (from Run history), the cloud identities defined for it, and
/// the Environment id cloud trust rules pin. Run history, approvals included, and the Cache stay with the old
/// Environment, which is not changed.
///
/// The secret store is a separate store from the Environment's, so the two
/// cannot share a transaction. The secrets are copied first; the
/// Environment, its eligibility, overlays and grants are then created in
/// one transaction. If either step fails, the copied secrets are deleted, so
/// no partial Environment is left. A crash between the two leaves only
/// secrets under a name no Environment has, which no Run can resolve and
/// which a retry refuses (409) until an admin deletes them. The new name is
/// claimed throughout: a second Duplicate to it is refused (409) before it
/// writes anything, and so is a create of it by the Environment PUT, so no
/// other Environment takes the name while this one's secrets are written.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/environments/{env}/duplicate",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "the environment to copy")
    ),
    request_body = DuplicateOrgEnvironmentRequest,
    summary = "Duplicate an org Environment, its rules, eligibility, overlays, grants and secrets",
    responses(
        (status = 201, body = DuplicateOrgEnvironmentResponse),
        (status = 400, description = "invalid name or display name, or an unknown field"),
        (status = 403, description = "not an org admin, or no step-up"),
        (status = 404, description = "no such Environment, or not configured"),
        (status = 409, description = "the new name is taken, secrets already exist under it, or another duplicate to it or a create of it is in progress")
    )
)]
pub(crate) async fn duplicate_org_environment(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
    StrictJson(body): StrictJson<DuplicateOrgEnvironmentRequest>,
) -> Result<(StatusCode, Json<DuplicateOrgEnvironmentResponse>), ApiError> {
    let mut claim = None;
    let answer = duplicate_org_environment_holding(st, headers, org, env, body, &mut claim).await;
    release_claim(claim).await;
    answer
}

/// [`duplicate_org_environment`], keeping the claim it takes in `claim`
/// for the caller to release.
async fn duplicate_org_environment_holding(
    st: GovernState,
    headers: HeaderMap,
    org: String,
    env: String,
    body: DuplicateOrgEnvironmentRequest,
    claim: &mut Option<EnvironmentNameClaim>,
) -> Result<(StatusCode, Json<DuplicateOrgEnvironmentResponse>), ApiError> {
    let scope = rbac_scope(&org, None);
    let principal = authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let store = governance_store(&st)?;
    let new_name = NewOrgEnvironmentName::parse(&body.name)?;
    let source = stored_environment(store, &org, &env).await?;
    let display_name =
        OrgEnvironmentDisplayName::for_duplicate(body.display_name.as_deref(), &source)?;
    // Held to the end of this function: from the checks below through the
    // secret writes, the Environment's transaction and any cleanup. The
    // caller releases it before answering. A second
    // Duplicate to the same name is refused here, before it writes anything,
    // and a create of the name by the PUT is refused while this is held, so
    // the cleanup never deletes secrets another Environment of the name
    // holds.
    let Some(held) = store.claim_environment_name(&org, &new_name).await? else {
        return Err(ApiError::Conflict(format!(
            "another duplicate to environment `{new_name}`, or a create of it, is in progress"
        )));
    };
    *claim = Some(held);
    // Under the claim, which the chart's apply takes too: no secret is
    // copied to an Environment of the chart's.
    super::chart(&st)
        .refuse_environment(&org, &new_name)
        .await?;
    if store.org_environment(&org, &new_name).await?.is_some() {
        return Err(ApiError::from(OrgEnvironmentError::already_exists(
            &org, &new_name,
        )));
    }

    // Every read happens before the first write, so a failed read changes
    // nothing.
    let projects = store.environment_projects(&org, &env).await?;
    let to_copy = match st.secrets.as_deref() {
        Some(secrets) => {
            refuse_leftover_secrets(&st, secrets, &org, &new_name).await?;
            environment_secrets(&st, secrets, &org, &env).await?
        }
        None => Vec::new(),
    };
    // Cloud identities are not copied: a copy would get a new id, which no
    // cloud trusts until its trust rule is changed on purpose (ADR-0090).
    let policies = match st.policies.as_deref() {
        Some(policies) => policies
            .list_in_org(&org)
            .await
            .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?
            .into_iter()
            .filter(|p| {
                let envs = &p.body.match_.environments;
                let selects = |name: &str| {
                    envs.iter()
                        .any(|g| scarab_policy::policy::glob_matches(g, name))
                };
                selects(&env) && !selects(&new_name)
            })
            .map(|p| DuplicatePolicyDto {
                project: p.scope.project().map(str::to_string),
                environments: p.body.match_.environments.clone(),
                id: p.id,
                name: p.name,
            })
            .collect(),
        None => Vec::new(),
    };
    let projects_with_runs = st.db.projects_with_runs_in(&org, &env).await?;
    let maintainers = maintainer_handles(&st, &org, &env).await?;

    // The secrets first (a separate store), then the Environment in one
    // transaction; either failing removes the copied secrets.
    let mut written_scopes = Vec::with_capacity(to_copy.len());
    let mut written_keys = Vec::with_capacity(to_copy.len());
    if let Some(secrets) = st.secrets.as_deref() {
        for (project, secret) in &to_copy {
            let scope = environment_scope(&org, project.as_deref(), &new_name);
            let key = secret.key.clone();
            if let Err(e) = secrets.put(&scope, secret.clone()).await {
                remove_copied_secrets(secrets, &written_scopes, &written_keys).await;
                return Err(crate::base::orgs::secret_err(e));
            }
            written_scopes.push(scope);
            written_keys.push(key);
        }
    }
    let now = st.clock.now().await.0;
    let created = match store
        .duplicate_environment(
            &org,
            &env,
            &new_name,
            &super::new_environment_id(),
            Some(&display_name),
            &principal.subject,
            now,
        )
        .await
    {
        Ok(created) => created,
        Err(e) => {
            if let Some(secrets) = st.secrets.as_deref() {
                remove_copied_secrets(secrets, &written_scopes, &written_keys).await;
            }
            return Err(ApiError::from(e));
        }
    };
    tracing::info!(
        org = %org,
        from = %env,
        to = %new_name,
        by = %principal.subject,
        secrets = to_copy.len(),
        "environment duplicated"
    );

    let mut secrets_by_project: Vec<DuplicatedSecretsDto> = Vec::new();
    let mut org_secrets: Vec<String> = Vec::new();
    for (project, secret) in &to_copy {
        let Some(project) = project else {
            org_secrets.push(secret.key.clone());
            continue;
        };
        match secrets_by_project.last_mut() {
            Some(last) if &last.project == project => last.keys.push(secret.key.clone()),
            _ => secrets_by_project.push(DuplicatedSecretsDto {
                project: project.clone(),
                keys: vec![secret.key.clone()],
            }),
        }
    }
    let copied = DuplicateCopiedDto {
        overlays: projects
            .iter()
            .filter(|r| r.overlay.is_some())
            .map(|r| r.project.clone())
            .collect(),
        privilege_grants: projects
            .iter()
            .filter(|r| r.privilege_grant.is_some())
            .map(|r| r.project.clone())
            .collect(),
        secrets: secrets_by_project,
        org_secrets,
    };
    let mut notes = vec![
        format!(
            "Run history, approvals included, and the Cache stay with {env}, which is not \
             changed and stays until an admin deletes it."
        ),
        "PluginConnections are not scoped to an Environment yet, so none is copied or \
         listed."
            .to_string(),
    ];
    if !maintainers.is_empty() {
        notes.push(format!(
            "The maintainers of {env} ({}) do not maintain the copy.",
            maintainers.join(", ")
        ));
    }
    let not_copied = DuplicateNotCopiedDto {
        policies,
        projects_with_runs,
        old_environment_id: source.id.as_str().to_string(),
        new_environment_id: created.id.as_str().to_string(),
        notes,
    };
    Ok((
        StatusCode::CREATED,
        Json(
            st.approvers()
                .shown(
                    &org,
                    DuplicateOrgEnvironmentResponse {
                        environment: (&created).into(),
                        copied,
                        not_copied,
                    },
                    true,
                )
                .await,
        ),
    ))
}

impl crate::base::people::ShowsPeople for DuplicateOrgEnvironmentResponse {
    fn refs(&self) -> Vec<&str> {
        self.environment.refs()
    }
    fn show(&mut self, people: &crate::base::people::People) {
        self.environment.show(people);
    }
}
