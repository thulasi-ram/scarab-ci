//! Cloud identities (ADR-0090): defining, listing, reading, changing and
//! deleting the named cloud roles a Step may ask for.
//!
//! An identity lives at a secret scope (the Org, an Environment, a Project,
//! or one Project in one Environment). Reading one needs Administer on its
//! Project (on the Org when it has none). Defining, changing or deleting one
//! needs a step-up and Administer on its Project for Project scope, or on
//! the Org for any scope that names an Environment: the Org admin governs
//! Environments, and an Environment+Project identity wins over the
//! Environment's own in that Environment's Runs. The one exception is
//! `GET /v1/cloud-identities/trust`, the install's public signing material,
//! which any signed-in caller reads. [`plugins`] is the read the form of a
//! `certificate` identity needs.

pub(crate) mod plugins;

use std::collections::BTreeSet;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_cloud_identity::{
    target_changes, CloudIdentity, CloudIdentityError, CloudIdentityForm, CloudIdentityId,
    CloudIdentityName, CloudIdentityService, LibraryLimit,
};
use scarab_engine::DbError;
use scarab_identity::{Action, Principal};
use scarab_policy::library::trust_match_key;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::libraries::trust_source_key;
use crate::api::org_environments::while_environment_exists;
use crate::api::secrets::secret_scope;
use crate::auth::{authenticate, authorize_scoped};
use crate::base::error::{ApiError, BodyRules, StrictJson};
use crate::base::orgs::{note_org, rbac_scope, refuse_reserved_org, stored_project_name};
use crate::base::write_headers::etag::{tag_of, unchanged_since_read, write_precondition};
use crate::state::AppState;
use crate::step_up::GuardCtx;

/// How a Step receives an identity's credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CloudIdentityFormDto {
    /// A token Scarab signs and writes into the Step's Pod.
    Token,
    /// A certificate Scarab signs and hands to a plugin, which exchanges it
    /// with the cloud.
    Certificate,
}

impl From<CloudIdentityFormDto> for CloudIdentityForm {
    fn from(form: CloudIdentityFormDto) -> Self {
        match form {
            CloudIdentityFormDto::Token => CloudIdentityForm::Token,
            CloudIdentityFormDto::Certificate => CloudIdentityForm::Certificate,
        }
    }
}

impl From<CloudIdentityForm> for CloudIdentityFormDto {
    fn from(form: CloudIdentityForm) -> Self {
        match form {
            CloudIdentityForm::Token => CloudIdentityFormDto::Token,
            CloudIdentityForm::Certificate => CloudIdentityFormDto::Certificate,
        }
    }
}

/// `POST /v1/orgs/{org}/cloud-identities` body. Another key is 400, naming
/// it.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateCloudIdentityRequest {
    /// The Project, for a Project or Environment+Project identity. Matched
    /// ignoring ASCII case; stored as the Project is spelled.
    #[serde(default)]
    pub project: Option<String>,
    /// The Environment, for an Environment or Environment+Project identity.
    #[serde(default)]
    pub environment: Option<String>,
    /// The name a Step asks for it by: `[a-z0-9][a-z0-9-]{0,62}`, unique in
    /// its scope.
    pub name: String,
    pub form: CloudIdentityFormDto,
    /// The token's audience. Required for `token`, refused for
    /// `certificate`.
    #[serde(default)]
    pub audience: Option<String>,
    /// The name of the org's plugin installation that serves the
    /// certificate. Required for `certificate`, refused for `token`.
    #[serde(default)]
    pub plugin: Option<String>,
    /// The plugin's settings (for AWS: the role, profile and trust anchor
    /// ARNs and the region), a JSON object of strings. Scarab checks them
    /// against the settings the plugin's manifest declares (no other key,
    /// every required one, each value matching its pattern) and reads
    /// nothing else in them. Refused for `token` unless empty.
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub settings: Option<serde_json::Value>,
    /// The identity's targets, 1 to 32: an object of a target's name (the rule
    /// of `name`) to what it has, a `certificate` identity's plugin settings
    /// (each checked as `settings` is) or a `token` one's
    /// `{"audience": "..."}`. A Step then names the target it gets
    /// credentials for. `audience` and `settings` are left out: each target
    /// has its own. `null` or left out: an identity with no targets.
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub targets: Option<serde_json::Value>,
    /// Limit the identity to the Steps of one installed library. `null` or
    /// left out: any Step that asks for it may have it.
    #[serde(default)]
    pub only_library: Option<LibraryLimitRequest>,
    /// Let a Step have the identity, for any of its targets, before anyone
    /// approves the Run. Only for an identity with an `environment`: the Run's
    /// ref must still be one the Environment allows. Its credentials then name
    /// the Environment as `before-approval-<id>`. Never changes. Left out:
    /// `false`.
    #[serde(default)]
    pub usable_before_approval: bool,
}

/// The library an identity is limited to. Another key is 400, naming it.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LibraryLimitRequest {
    /// The library's source, `<host>/<owner>/<repo>//<path>`; an `@<commit>`
    /// is dropped. The org must have it installed.
    pub source: String,
    /// The forge's id of the library's repository. Omitted: the installed
    /// version's. Refused with 409 when no version from that repository is
    /// installed.
    #[serde(default)]
    pub repository_id: Option<u64>,
}

/// The library an identity is limited to: only Steps written by a version of
/// this file, fetched from this repository, get a credential for it.
#[derive(Debug, Serialize, ToSchema)]
pub struct LibraryLimitDto {
    /// `<host>/<owner>/<repo>//<path>`, without a commit.
    pub source: String,
    /// The forge's id of the repository.
    pub repository_id: u64,
}

/// The name and form rules, which the step-up guard also applies before it
/// asks for a passkey. Whether the Project and the Environment exist needs
/// the stores, so the handler alone checks that.
impl BodyRules for CreateCloudIdentityRequest {
    fn refusal(&self) -> Option<String> {
        self.parts().err().map(|e| e.to_string())
    }
}

impl CreateCloudIdentityRequest {
    fn parts(&self) -> Result<(CloudIdentityName, CloudIdentityService), CloudIdentityError> {
        let empty = |part: &Option<String>| part.as_deref() == Some("");
        if empty(&self.project) || empty(&self.environment) {
            return Err(CloudIdentityError::Invalid(
                "project and environment must not be empty; leave one out instead".into(),
            ));
        }
        if self.usable_before_approval && self.environment.is_none() {
            return Err(CloudIdentityError::Invalid(
                "only an identity with an `environment` can be usable before approval: nobody \
                 approves a Run with no Environment"
                    .into(),
            ));
        }
        Ok((
            CloudIdentityName::parse(&self.name)?,
            service_of(
                self.form.into(),
                self.audience.clone(),
                self.plugin.clone(),
                self.settings.clone(),
                self.targets.clone(),
            )?,
        ))
    }
}

/// The service of a `form` identity from a request's parts. One with targets
/// has its audience or its settings in each target, so a request that has them
/// beside `targets` too is refused, not read in part.
fn service_of(
    form: CloudIdentityForm,
    audience: Option<String>,
    plugin: Option<String>,
    settings: Option<serde_json::Value>,
    targets: Option<serde_json::Value>,
) -> Result<CloudIdentityService, CloudIdentityError> {
    let Some(targets) = targets else {
        return CloudIdentityService::new(form, audience, plugin, settings);
    };
    let has_settings = settings
        .is_some_and(|s| !(s.is_null() || s.as_object().is_some_and(serde_json::Map::is_empty)));
    if audience.is_some() || has_settings {
        return Err(CloudIdentityError::Invalid(
            "an identity with `targets` has an audience or settings in each target; leave \
             `audience` and `settings` out"
                .into(),
        ));
    }
    CloudIdentityService::with_targets(form, plugin, targets)
}

/// `PUT /v1/orgs/{org}/cloud-identities/{id}` body: the identity's new
/// audience, plugin, settings, targets and library limit, under the rules of its form. Another key
/// (`name`, `form`, `project`, `environment`, `usable_before_approval`, all
/// fixed) is 400, naming it.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateCloudIdentityRequest {
    #[serde(default)]
    pub audience: Option<String>,
    #[serde(default)]
    pub plugin: Option<String>,
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub settings: Option<serde_json::Value>,
    /// Every target the identity has from now on, as in the request that
    /// defines one, or `null` for none. An identity that has targets is
    /// changed only by a request that has this field: left out, the request
    /// is refused with 400, so a client that does not know of them cannot
    /// remove them.
    #[serde(default, deserialize_with = "sent")]
    #[schema(value_type = Option<Object>)]
    pub targets: Option<Option<serde_json::Value>>,
    /// The one library whose Steps may have the identity, or `null` for any
    /// Step. An identity that has a limit is changed only by a request that
    /// has this field: left out, the request is refused with 400, so a client
    /// that does not know of the limit cannot remove it.
    #[serde(default, deserialize_with = "sent")]
    #[schema(value_type = Option<LibraryLimitRequest>)]
    pub only_library: Option<Option<LibraryLimitRequest>>,
}

/// `Some` of a field the request has, `null` included.
fn sent<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// The form rules need the stored identity's form, so the handler alone
/// applies them.
impl BodyRules for UpdateCloudIdentityRequest {}

/// `GET /v1/orgs/{org}/cloud-identities` query: without either key, every
/// identity of the org; with them, those at exactly that scope; with
/// `project` and `every_environment`, the Project's own identities and its
/// identities in every Environment. Another key is 400, naming it.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct CloudIdentityScopeQuery {
    /// The Project (matched ignoring ASCII case).
    #[serde(default)]
    pub project: Option<String>,
    /// The Environment.
    #[serde(default)]
    pub environment: Option<String>,
    /// With `project` and no `environment`: also the Project's identities
    /// in every Environment, the ones it may no longer deploy into
    /// included. Refused without `project`, or with `environment`.
    #[serde(default)]
    pub every_environment: bool,
}

/// A cloud identity.
#[derive(Debug, Serialize, ToSchema)]
pub struct CloudIdentityDto {
    /// Opaque, made by the server: the subject of every credential signed
    /// for it, which the cloud's trust rule pins.
    pub id: String,
    pub org: String,
    /// The Project of a Project or Environment+Project identity.
    pub project: Option<String>,
    /// The Environment of an Environment or Environment+Project identity.
    pub environment: Option<String>,
    pub name: String,
    pub form: CloudIdentityFormDto,
    pub audience: Option<String>,
    pub plugin: Option<String>,
    /// Empty for an identity with targets.
    #[schema(value_type = Object)]
    pub settings: serde_json::Value,
    /// Its targets, by name: each one's plugin settings, or
    /// `{"audience": "..."}` for a `token` identity. `null` for none.
    #[schema(value_type = Option<Object>)]
    pub targets: Option<serde_json::Value>,
    /// The one library whose Steps may have it; `null` for any Step.
    pub only_library: Option<LibraryLimitDto>,
    /// A Step may have it before anyone approves the Run.
    pub usable_before_approval: bool,
    /// Unix ms.
    pub created_at: i64,
    /// Unix ms.
    pub updated_at: i64,
    pub created_by: String,
    /// The identity's entity tag, for `If-Match` on its PUT.
    pub etag: String,
    /// For an Environment+Project identity: whether the Project may deploy
    /// into the Environment now. While it may not, no Run of the Project
    /// runs in the Environment, so no Step gets the identity; it is kept,
    /// and used again once the Project is eligible. `null` for every other
    /// scope, and when this server does not govern Environments.
    pub project_eligible: Option<bool>,
}

impl CloudIdentityDto {
    /// `identity` as an answer shows it, with whether its Project may
    /// deploy into its Environment (`project_eligible`).
    fn new(identity: &CloudIdentity, project_eligible: Option<bool>) -> Self {
        let service = &identity.service;
        CloudIdentityDto {
            id: identity.id.to_string(),
            org: identity.scope.org().to_string(),
            project: identity.scope.project().map(str::to_string),
            environment: identity.scope.environment().map(|(_, e)| e.to_string()),
            name: identity.name.to_string(),
            form: service.form().into(),
            audience: service.audience().map(str::to_string),
            plugin: service.plugin().map(str::to_string),
            settings: service.settings(),
            targets: service.targets(),
            only_library: identity.only_library.as_ref().map(|l| LibraryLimitDto {
                source: l.source.clone(),
                repository_id: l.repository_id,
            }),
            usable_before_approval: identity.usable_before_approval,
            created_at: identity.created_at,
            updated_at: identity.updated_at,
            created_by: identity.created_by.clone(),
            etag: identity_etag(identity),
            project_eligible,
        }
    }

    /// `identity` as an answer shows it, its Project's eligibility for its
    /// Environment read now.
    async fn read(st: &AppState, identity: &CloudIdentity) -> Result<Self, ApiError> {
        let eligible = match (
            identity.scope.project(),
            identity.scope.environment(),
            st.environment_governance.as_deref(),
        ) {
            (Some(project), Some((org, environment)), Some(governance)) => governance
                .deploy_governance(org, project, environment)
                .await?
                .map(|g| g.eligible),
            _ => None,
        };
        Ok(Self::new(identity, eligible))
    }
}

/// A cloud identity's entity tag, over all that is stored of it, so a field
/// added to [`CloudIdentity`] is in the tag too.
fn identity_etag(identity: &CloudIdentity) -> String {
    tag_of(identity)
}

/// A `certificate` identity's settings checked against the settings its
/// plugin's manifest declares (ADR-0090): the plugin must be installed in
/// `org` and approved to provide step credentials. The settings of each of its
/// targets are checked, and the refusal names the target. A `token` identity
/// has none to check.
async fn check_plugin_settings(
    st: &AppState,
    org: &str,
    service: &CloudIdentityService,
) -> Result<(), ApiError> {
    let Some(plugin) = service.plugin() else {
        return Ok(());
    };
    let not_serving = || {
        ApiError::Conflict(format!(
            "plugin `{plugin}` is not installed in `{org}`, or was not approved to provide step \
             credentials; install it first, so its settings can be checked"
        ))
    };
    let plugins = st.plugins.as_deref().ok_or_else(not_serving)?;
    let installation = plugins
        .installation(org, plugin)
        .await
        .map_err(crate::plugin::store::plugin_store_api_error)?;
    let registration = installation
        .as_ref()
        .filter(|i| i.manifest.provides_step_credentials())
        .and_then(|i| i.manifest.step_credential())
        .ok_or_else(not_serving)?;
    let check = |settings: serde_json::Value| {
        let settings = match settings {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        registration
            .check_identity_settings(&settings)
            .map_err(|e| format!("settings: {e}"))
    };
    match service.targets() {
        Some(serde_json::Value::Object(targets)) => {
            for (target, settings) in targets {
                check(settings)
                    .map_err(|e| ApiError::BadRequest(format!("target `{target}`: {e}")))?;
            }
            Ok(())
        }
        _ => check(service.settings()).map_err(ApiError::BadRequest),
    }
}

/// Say in the operation's audit record that `identity` is usable before
/// approval, when it is: a target added to it, or its settings changed, reach
/// Runs nobody approved.
fn note_before_approval(guard: &GuardCtx, identity: &CloudIdentity) {
    if identity.usable_before_approval {
        guard.note_completed("usable_before_approval", true.into());
    }
}

/// Say in the operation's audit record which targets it adds, changes and
/// removes, by name. The guard writes the record once the handler answers.
fn note_target_changes(
    guard: &GuardCtx,
    was: Option<&CloudIdentityService>,
    now: Option<&CloudIdentityService>,
) {
    let changes = target_changes(was, now);
    for (key, names) in [
        ("targets_added", changes.added),
        ("targets_changed", changes.changed),
        ("targets_removed", changes.removed),
    ] {
        if !names.is_empty() {
            guard.note_completed(key, names.into());
        }
    }
}

/// The limit `asked` sets: its repository is the one the org's installed
/// versions of the library are from, so a limit always names one, and never
/// holds by the source's name alone. `was`, the identity's limit now, may be
/// kept after the library was removed.
async fn library_limit(
    st: &AppState,
    org: &str,
    asked: LibraryLimitRequest,
    was: Option<&LibraryLimit>,
) -> Result<LibraryLimit, ApiError> {
    let source = trust_source_key(&asked.source)?;
    if let Some(was) = was {
        if trust_match_key(&was.source) == trust_match_key(&source)
            && asked.repository_id.is_none_or(|id| id == was.repository_id)
        {
            return Ok(was.clone());
        }
    }
    let conflict = |why: String| Err(ApiError::Conflict(why));
    let installed: BTreeSet<Option<u64>> = match st.libraries.as_deref() {
        Some(libraries) => libraries
            .stored_repositories(org, &source)
            .await?
            .into_iter()
            .filter(|r| r.version.is_some_and(|v| v.installed))
            .map(|r| r.repository_id)
            .collect(),
        None => BTreeSet::new(),
    };
    if installed.is_empty() {
        return conflict(format!(
            "`{org}` has no library installed from `{source}`; install it first"
        ));
    }
    let known: Vec<u64> = installed.iter().copied().flatten().collect();
    let repository_id = match (asked.repository_id, known.as_slice()) {
        (Some(id), _) if known.contains(&id) => id,
        (Some(id), _) => {
            return conflict(format!(
                "no version of `{source}` from repository id {id} is installed in `{org}`"
            ))
        }
        (None, [id]) if installed.len() == 1 => *id,
        (None, []) => {
            return conflict(format!(
                "Scarab has not recorded which repository `{source}` was installed from; fetch \
                 the library again first. If its page still shows no repository id, remove the \
                 library, then fetch and install it again"
            ))
        }
        (None, _) => {
            return conflict(format!(
                "`{source}` is installed from more than one repository; name the one you mean \
                 with `repository_id`"
            ))
        }
    };
    Ok(LibraryLimit {
        source,
        repository_id,
    })
}

fn identity_err(e: CloudIdentityError) -> ApiError {
    match e {
        CloudIdentityError::Invalid(m) => ApiError::BadRequest(m),
        CloudIdentityError::Backend(m) => ApiError::Db(DbError::Other(m)),
    }
}

/// A new identity id, from the OS RNG.
fn new_identity_id() -> CloudIdentityId {
    let mut bytes = [0u8; scarab_cloud_identity::CLOUD_IDENTITY_ID_RANDOM_CHARS];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
    CloudIdentityId::from_random_bytes(bytes)
}

/// What a caller does with an identity, which decides where it needs
/// Administer.
#[derive(Clone, Copy)]
enum IdentityAccess {
    /// Read it: Administer on its Project, or on the Org when it has none.
    Read,
    /// Define, change or delete it: as [`IdentityAccess::Read`], except that
    /// a scope naming an Environment needs Administer on the Org. A Project
    /// admin must not define an Environment+Project identity, which wins over
    /// the Environment's own, and send an approved deploy to an account they
    /// own.
    Write,
}

impl IdentityAccess {
    /// The RBAC scope whose Administer this access needs, for an identity of
    /// `org` at `project` (if any), in an Environment when
    /// `names_environment`.
    fn rbac_scope(
        self,
        org: &str,
        project: Option<&str>,
        names_environment: bool,
    ) -> scarab_identity::Scope {
        match self {
            IdentityAccess::Write if names_environment => rbac_scope(org, None),
            _ => rbac_scope(org, project),
        }
    }
}

/// Identity `id` of `org`, once the caller holds Administer where `access`
/// needs it. An id the org has no identity for (or that is no id) is 404 to
/// a caller with Administer on the Org, and 403 to anyone else, so a caller
/// with a role on one Project learns nothing about other ids. With no store
/// wired the same caller gets 404.
async fn authorized_identity(
    st: &AppState,
    headers: &HeaderMap,
    access: IdentityAccess,
    org: &str,
    id: &str,
) -> Result<(CloudIdentity, Principal), ApiError> {
    let found = match (st.cloud_identities.as_deref(), CloudIdentityId::parse(id)) {
        (Some(store), Ok(id)) => store.cloud_identity(org, &id).await.map_err(identity_err)?,
        _ => None,
    };
    match found {
        Some(identity) => {
            let scope = access.rbac_scope(
                org,
                identity.scope.project(),
                identity.scope.environment().is_some(),
            );
            let principal = authorize_scoped(st, headers, Action::Administer, Some(&scope)).await?;
            Ok((identity, principal))
        }
        None => {
            authorize_scoped(
                st,
                headers,
                Action::Administer,
                Some(&rbac_scope(org, None)),
            )
            .await?;
            Err(ApiError::NotFound)
        }
    }
}

/// List the org's cloud identities: every one, or with `project` and/or
/// `environment` those at exactly that scope. Needs Administer on the scope
/// listed (the Org when neither is given), as listing secrets does.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/cloud-identities",
    params(("org" = String, Path, description = "org"), CloudIdentityScopeQuery),
    summary = "List cloud identities",
    responses(
        (status = 200, body = Vec<CloudIdentityDto>),
        (status = 403, description = "no Administer on the scope"),
        (status = 404, description = "cloud identities not configured")
    )
)]
pub(crate) async fn list_cloud_identities(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(q): Query<CloudIdentityScopeQuery>,
) -> Result<Json<Vec<CloudIdentityDto>>, ApiError> {
    // The Project as stored when the org has it, else as typed, so an
    // identity left by a repository since removed can still be listed.
    let project = match q.project {
        Some(typed) => Some(
            stored_project_name(st.connections.as_deref(), &org, &typed)
                .await?
                .unwrap_or(typed),
        ),
        None => None,
    };
    if q.every_environment && (project.is_none() || q.environment.is_some()) {
        return Err(ApiError::BadRequest(
            "every_environment needs project, and no environment".into(),
        ));
    }
    let scope = rbac_scope(&org, project.as_deref());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let store = st.cloud_identities.as_ref().ok_or(ApiError::NotFound)?;
    let identities = match (project, q.environment) {
        (None, None) => store.cloud_identities_of(&org).await,
        (Some(project), None) if q.every_environment => {
            store.cloud_identities_of(&org).await.map(|all| {
                all.into_iter()
                    .filter(|i| {
                        i.scope
                            .project()
                            .is_some_and(|p| p.eq_ignore_ascii_case(&project))
                    })
                    .collect()
            })
        }
        (project, environment) => {
            let scope = secret_scope(org, project, environment)?;
            store.cloud_identities_at(&scope).await
        }
    }
    .map_err(identity_err)?;
    let mut out = Vec::with_capacity(identities.len());
    for identity in &identities {
        out.push(CloudIdentityDto::read(&st, identity).await?);
    }
    Ok(Json(out))
}

/// Define a cloud identity at a scope: the Org (neither `project` nor
/// `environment`), an Environment (`environment`), a Project (`project`) or
/// one Project in one Environment (both). Needs a step-up, and Administer
/// on the Project for Project scope or on the Org for any other. The answer carries the new identity's id, which is the
/// subject of every credential signed for it.
///
/// Its scope, name, form and whether it is usable before approval are fixed
/// once it exists. To move an identity
/// to another scope, create a new one there (it gets a new id) and delete
/// the old one: the cloud's trust rule pins the id, so it has to be
/// changed on purpose to trust the new identity.
///
/// A `project` that is no Project of the org, or an `environment` that does
/// not exist, is refused (409), as is a name the scope already holds.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/cloud-identities",
    params(("org" = String, Path, description = "org")),
    request_body = CreateCloudIdentityRequest,
    summary = "Define a cloud identity",
    responses(
        (status = 201, body = CloudIdentityDto, description = "defined"),
        (status = 400, description = "a name, form, audience, plugin, settings or targets that break their rules, `usable_before_approval` with no `environment`, or settings the plugin does not declare or accept"),
        (status = 403, description = "no Administer on the Project (on the Org for a scope that names an Environment), or no step-up"),
        (status = 404, description = "cloud identities not configured"),
        (status = 409, description = "no such Project or Environment, the library in `only_library` is not installed or its repository's id is not recorded, the scope holds an identity of that name, or the plugin is not installed or does not provide step credentials")
    )
)]
pub(crate) async fn create_cloud_identity(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(req): StrictJson<CreateCloudIdentityRequest>,
) -> Result<(StatusCode, Json<CloudIdentityDto>), ApiError> {
    // Authorized on the Project as stored, so a role on it covers any
    // spelling of its name; refused only after that, so a caller with no
    // role there learns nothing about which Projects exist. A scope naming
    // an Environment is authorized on the Org.
    let stored = match req.project.as_deref() {
        Some(typed) => Some(stored_project_name(st.connections.as_deref(), &org, typed).await?),
        None => None,
    };
    let rbac_project = match (&stored, &req.project) {
        (Some(Some(project)), _) => Some(project.as_str()),
        (_, typed) => typed.as_deref(),
    };
    let scope = IdentityAccess::Write.rbac_scope(&org, rbac_project, req.environment.is_some());
    let principal = authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    refuse_reserved_org(&org, "hold cloud identities")?;
    let project = match stored {
        Some(Some(project)) => Some(project),
        Some(None) => {
            return Err(ApiError::Conflict(format!(
                "`{org}` has no project `{}`; enable its repository on the org's Repositories \
                 page first, or check the name",
                req.project.as_deref().unwrap_or_default()
            )))
        }
        None => None,
    };
    let store = st.cloud_identities.as_ref().ok_or(ApiError::NotFound)?;
    let (name, service) = req.parts().map_err(identity_err)?;
    check_plugin_settings(&st, &org, &service).await?;
    let only_library = match req.only_library {
        Some(asked) => Some(library_limit(&st, &org, asked, None).await?),
        None => None,
    };
    note_org(st.connections.as_deref(), &org).await?;
    let scope = secret_scope(org, project, req.environment)?;
    let now = st.clock.now().await.0;
    let identity = CloudIdentity {
        id: new_identity_id(),
        scope,
        name,
        service,
        only_library,
        usable_before_approval: req.usable_before_approval,
        created_at: now,
        updated_at: now,
        created_by: principal.subject,
    };
    let insert = async {
        if store
            .insert_cloud_identity(&identity)
            .await
            .map_err(identity_err)?
        {
            Ok(())
        } else {
            Err(ApiError::Conflict(format!(
                "this scope already has a cloud identity named `{}`",
                identity.name
            )))
        }
    };
    while_environment_exists(
        st.environment_governance.as_deref(),
        st.org_environments.as_deref(),
        &identity.scope,
        "defining its cloud identities",
        insert,
    )
    .await?;
    note_target_changes(&guard, None, Some(&identity.service));
    note_before_approval(&guard, &identity);
    Ok((
        StatusCode::CREATED,
        Json(CloudIdentityDto::read(&st, &identity).await?),
    ))
}

/// Read one cloud identity. Needs Administer on its scope.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/cloud-identities/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "cloud identity id")
    ),
    summary = "Read a cloud identity",
    responses(
        (status = 200, body = CloudIdentityDto),
        (status = 403, description = "no Administer on its scope"),
        (status = 404, description = "no such identity, or not configured")
    )
)]
pub(crate) async fn get_cloud_identity(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<CloudIdentityDto>, ApiError> {
    let (identity, _) = authorized_identity(&st, &headers, IdentityAccess::Read, &org, &id).await?;
    Ok(Json(CloudIdentityDto::read(&st, &identity).await?))
}

/// Change a cloud identity's audience, plugin, settings, targets and library limit,
/// under the rules of its form. Needs a step-up, and Administer on its Project for Project
/// scope or on the Org for any other.
///
/// Only these five change. Its scope, name, form and whether it is usable
/// before approval are fixed: to move
/// it to another scope, create a new identity there, which gets a new id,
/// so the cloud's trust rule has to be changed on purpose to trust it.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/cloud-identities/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "cloud identity id"),
        ("If-Match" = Option<String>, Header, description = "replace only the identity whose `etag` this is")
    ),
    request_body = UpdateCloudIdentityRequest,
    summary = "Change a cloud identity",
    responses(
        (status = 200, body = CloudIdentityDto, description = "changed"),
        (status = 400, description = "no `only_library` for an identity that has a limit, no `targets` for one that has targets, an audience, plugin or settings its form does not take, settings the plugin does not declare or accept, or a malformed precondition"),
        (status = 403, description = "no Administer on its Project (on the Org for a scope that names an Environment), or no step-up"),
        (status = 404, description = "no such identity, or not configured"),
        (status = 409, description = "the plugin is not installed or does not provide step credentials, the library in `only_library` is not installed or its repository's id is not recorded, or someone changed the limit or the targets since the request read them"),
        (status = 412, description = "`If-Match` did not hold: the identity changed since it was read; reload")
    )
)]
pub(crate) async fn update_cloud_identity(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
    StrictJson(req): StrictJson<UpdateCloudIdentityRequest>,
) -> Result<Json<CloudIdentityDto>, ApiError> {
    let (mut identity, _) =
        authorized_identity(&st, &headers, IdentityAccess::Write, &org, &id).await?;
    let store = st.cloud_identities.as_ref().ok_or(ApiError::NotFound)?;
    // A change made between this read and the write is the store's to refuse,
    // when it is one of the targets or of the limit.
    unchanged_since_read(
        &write_precondition(&headers)?,
        Some(&identity_etag(&identity)),
        "this cloud identity",
    )?;
    if req.targets.is_none() && !identity.service.target_names().is_empty() {
        let names: Vec<String> = identity
            .service
            .target_names()
            .iter()
            .map(|t| format!("`{t}`"))
            .collect();
        return Err(ApiError::BadRequest(format!(
            "this identity has targets ({}); send `targets` with every one it keeps, or `null` \
             to make it an identity with none",
            names.join(", ")
        )));
    }
    let service = service_of(
        identity.form(),
        req.audience,
        req.plugin,
        req.settings,
        req.targets.flatten(),
    )
    .map_err(identity_err)?;
    let read = identity.clone();
    identity.service = service;
    check_plugin_settings(&st, &org, &identity.service).await?;
    identity.only_library = match (req.only_library, &read.only_library) {
        (Some(Some(asked)), was) => Some(library_limit(&st, &org, asked, was.as_ref()).await?),
        (Some(None), _) | (None, None) => None,
        (None, Some(limit)) => {
            return Err(ApiError::BadRequest(format!(
                "this identity is limited to steps of the library `{}`; send `only_library` with \
                 that `source` to keep the limit, or `null` to remove it",
                limit.source
            )))
        }
    };
    identity.updated_at = st.clock.now().await.0;
    let updated = store
        .update_cloud_identity(&identity, &read)
        .await
        .map_err(identity_err)?;
    if !updated {
        // Deleted, or its limit or its targets changed, since it was read.
        let now = store
            .cloud_identity(&org, &identity.id)
            .await
            .map_err(identity_err)?;
        return Err(match now {
            Some(_) => ApiError::Conflict(
                "someone changed this identity's targets or the library it is limited to since it \
                 was read; reload it and make the change again"
                    .into(),
            ),
            None => ApiError::NotFound,
        });
    }
    note_target_changes(&guard, Some(&read.service), Some(&identity.service));
    note_before_approval(&guard, &identity);
    Ok(Json(CloudIdentityDto::read(&st, &identity).await?))
}

/// Delete a cloud identity. Needs a step-up, and Administer on its Project
/// for Project scope or on the Org for any other.
/// Credentials already signed for it stay valid until they expire.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/cloud-identities/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "cloud identity id")
    ),
    summary = "Delete a cloud identity",
    responses(
        (status = 204, description = "deleted"),
        (status = 403, description = "no Administer on its Project (on the Org for a scope that names an Environment), or no step-up"),
        (status = 404, description = "no such identity, or not configured")
    )
)]
pub(crate) async fn delete_cloud_identity(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let (identity, _) =
        authorized_identity(&st, &headers, IdentityAccess::Write, &org, &id).await?;
    let store = st.cloud_identities.as_ref().ok_or(ApiError::NotFound)?;
    if store
        .delete_cloud_identity(&org, &identity.id)
        .await
        .map_err(identity_err)?
    {
        note_target_changes(&guard, Some(&identity.service), None);
        note_before_approval(&guard, &identity);
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

/// What a cloud is configured with once to trust this install's cloud
/// identity credentials. Public material only: no key.
#[derive(Debug, Serialize, ToSchema)]
pub struct CloudIdentityTrustDto {
    /// The `iss` of every token. Nothing fetches it.
    pub issuer: String,
    /// Every token public key, as a JWKS document (`{"keys": [...]}`): what
    /// a cloud that takes tokens (a GCP workload identity provider, Vault)
    /// is given.
    #[schema(value_type = Object)]
    pub jwks: serde_json::Value,
    /// Every CA certificate, PEM blocks one after the other: what a cloud
    /// that takes certificates (an AWS Roles Anywhere trust anchor) is
    /// given, through the plugin that serves it.
    pub ca_bundle_pem: String,
    /// Whether this install's placement config gives every Step a
    /// ServiceAccount. A Step that asks for a cloud identity does not get
    /// it, and so loses that ServiceAccount's cloud role. Which one it is
    /// is on the Run page only.
    pub steps_lose_service_account: bool,
}

/// **This install's cloud identity trust material**: the token issuer, the
/// JWKS and the CA bundle, as `scarab identity export` prints them. Any
/// signed-in caller may read it.
#[utoipa::path(
    get,
    path = "/v1/cloud-identities/trust",
    summary = "The issuer, JWKS and CA bundle clouds are given to trust cloud identity credentials",
    responses(
        (status = 200, body = CloudIdentityTrustDto),
        (status = 401, description = "not signed in"),
        (status = 404, description = "cloud identities are off")
    )
)]
pub(crate) async fn cloud_identity_trust(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<CloudIdentityTrustDto>, ApiError> {
    authenticate(&st, &headers, Action::Read).await?;
    let signer = st
        .cloud_identity_signer
        .as_deref()
        .ok_or(ApiError::NotFound)?;
    let trust = signer.trust();
    Ok(Json(CloudIdentityTrustDto {
        issuer: trust.issuer,
        jwks: trust.jwks,
        ca_bundle_pem: trust.ca_bundle_pem,
        steps_lose_service_account: st
            .placement
            .as_deref()
            .is_some_and(|p| p.sets_shared_service_account()),
    }))
}
