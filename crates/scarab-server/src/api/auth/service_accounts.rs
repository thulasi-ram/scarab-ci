//! An org's service accounts (ADR-0110): who an agent or a service is when no
//! one person stands behind each of its requests.
//!
//! What gives access (creating one, a role, a token, enabling it again) takes
//! an org admin in a signed-in browser, with a passkey. What takes access
//! away takes an org admin.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use scarab_engine::DbError;
use scarab_identity::{
    names_a_group, service_account_handle, service_account_name, Action, PrincipalToken,
    PrincipalTokenKind, Scope, SecurityEvent, ServiceAccount, ServiceAccountError,
    ServiceAccountRole, ServiceAccountStore, MAX_SERVICE_ACCOUNT_ROLE, SERVICE_ACCOUNT_OPERATIONS,
    SERVICE_ACCOUNT_TOKEN_PREFIX,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::api::auth::parse_role_name;
use crate::api::auth::rbac::administered_org;
use crate::api::auth::tokens::{
    checked_expiry, checked_token_name, minted, new_token_value, token_operation_list, ApiTokenDto,
    MintedTokenDto,
};
use crate::api::secrets::secret_match::refuse_unless_browser;
use crate::auth::roles::principal_has_access;
use crate::auth::{authenticate, Caller};
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::{note_org, refuse_reserved_org, stored_project_name, KnownOrg};
use crate::base::people::ApproverDto;
use crate::state::{flush_api_token_uses, AppState};
use crate::step_up::ops::{self, Op};
use crate::step_up::{self, GuardCtx};

impl From<ServiceAccountError> for ApiError {
    fn from(e: ServiceAccountError) -> Self {
        match e {
            ServiceAccountError::NotFound => ApiError::NotFound,
            e @ ServiceAccountError::NameTaken(_) => ApiError::Conflict(e.to_string()),
            ServiceAccountError::Store(m) => ApiError::Db(DbError::Other(m)),
        }
    }
}

/// `POST /v1/orgs/{org}/service-accounts` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateServiceAccountRequest {
    /// 1 to 64 lowercase letters, digits and `-`. It never changes, and it is
    /// not given out again after the service account is deleted.
    pub name: String,
    /// Whom to ask about it: a person's handle or id, or a group's id.
    pub contact: String,
}

/// `PUT /v1/orgs/{org}/service-accounts/{id}/contact` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ServiceAccountContactRequest {
    /// A person's handle or id, or a group's id.
    pub contact: String,
}

/// `PUT /v1/orgs/{org}/service-accounts/{id}/roles` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ServiceAccountRoleRequest {
    /// The repository the role is on; absent for the whole org.
    #[serde(default)]
    pub project: Option<String>,
    /// `viewer`: a service account can only read.
    pub role: String,
}

/// `DELETE /v1/orgs/{org}/service-accounts/{id}/roles` query.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct ServiceAccountRoleQuery {
    /// The repository the role is on; absent for the role on the org.
    #[serde(default)]
    pub project: Option<String>,
}

/// `POST /v1/orgs/{org}/service-accounts/{id}/tokens` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MintServiceAccountTokenRequest {
    /// What tells this token from the others in the list.
    pub name: String,
    /// Lifetime in days, `1..=365`.
    pub expires_in_days: u32,
    /// The ApiOperations it may use, at least one of `account.read`,
    /// `repo.read`, `run.read`, `run.artifacts.read`, `step.logs.read` and
    /// `step.workspace.read`.
    pub operations: Vec<String>,
}

/// Whom to ask about a service account.
#[derive(Debug, Serialize, ToSchema)]
pub struct ServiceAccountContactDto {
    #[serde(flatten)]
    pub who: ApproverDto,
    /// `false` when the person holds no role in the org any more, or the
    /// group is gone or empty: name someone else.
    pub has_access: bool,
}

/// A role a service account holds.
#[derive(Debug, Serialize, ToSchema)]
pub struct ServiceAccountRoleDto {
    /// The repository; absent for the whole org.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub role: String,
    /// The handle of the admin who gave it.
    pub given_by: String,
    /// Unix ms.
    pub given_at: i64,
}

/// A service account of an org.
#[derive(Debug, Serialize, ToSchema)]
pub struct ServiceAccountDto {
    pub id: String,
    pub name: String,
    /// `service:<org>/<name>`: how Scarab shows it wherever it acts.
    pub handle: String,
    pub contact: ServiceAccountContactDto,
    /// The handle of the admin who created it.
    pub created_by: String,
    /// Unix ms.
    pub created_at: i64,
    /// Unix ms since when its tokens are refused; absent while it works.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_at: Option<i64>,
    pub roles: Vec<ServiceAccountRoleDto>,
    /// Its tokens, newest first: the records, never a value.
    pub tokens: Vec<ApiTokenDto>,
    /// Unix ms of the last request with any of `tokens`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
}

fn store(st: &AppState) -> Result<&dyn ServiceAccountStore, ApiError> {
    st.service_accounts.as_deref().ok_or(ApiError::NotFound)
}

/// A request to change `org`'s service accounts, by an admin of it.
struct Change<'a> {
    st: &'a AppState,
    org: String,
    caller: Caller,
    op: &'static Op,
}

impl<'a> Change<'a> {
    async fn by_admin(
        st: &'a AppState,
        headers: &HeaderMap,
        org: &str,
        known: Option<Extension<KnownOrg>>,
        op: &'static Op,
    ) -> Result<Change<'a>, ApiError> {
        let (org, caller) = administered_org(st, headers, org, known, None).await?;
        refuse_reserved_org(&org, "have service accounts")?;
        Ok(Change {
            st,
            org,
            caller,
            op,
        })
    }

    /// The live service account `id` of the org, or a 404.
    async fn account(&self, id: &str) -> Result<ServiceAccount, ApiError> {
        store(self.st)?
            .service_account(id)
            .await?
            .filter(|a| a.org == self.org && a.deleted_at.is_none())
            .ok_or(ApiError::NotFound)
    }

    /// The event of this change to the service account `handle`.
    async fn event(
        &self,
        handle: &str,
        confirmation: Option<String>,
        detail: serde_json::Value,
    ) -> SecurityEvent {
        let now = self.st.clock.now().await.0;
        let org = Some(self.org.clone());
        let mut event =
            step_up::change_event(&self.caller, self.op, org, &[handle], confirmation, now);
        event.detail = detail;
        event
    }

    /// The id of the person or group `typed` names, who must have access to
    /// the org now.
    async fn contact(&self, typed: &str) -> Result<String, ApiError> {
        let typed = typed.trim();
        if typed.is_empty() {
            return Err(ApiError::BadRequest(
                "a service account needs a `contact`: a person or a group to ask about it".into(),
            ));
        }
        let id = self
            .st
            .approvers()
            .checked(&self.org, &[typed.to_string()], &[])
            .await?
            .remove(0);
        if !contact(self.st, &self.org, &id).await.has_access {
            return Err(ApiError::BadRequest(format!(
                "`{typed}` has no access to `{}`, so nobody there could answer for the service \
                 account",
                self.org
            )));
        }
        Ok(id)
    }
}

/// `contact`, a person's id or a group's, as the page shows it.
async fn contact(st: &AppState, org: &str, contact: &str) -> ServiceAccountContactDto {
    let people = st.approvers().people(org, [contact], false).await;
    let who = people.approvers(&[contact.to_string()]).remove(0);
    let has_access = if names_a_group(contact) {
        who.size > 0
    } else {
        principal_has_access(st, contact, org).await
    };
    ServiceAccountContactDto { who, has_access }
}

/// `accounts` of `org` as the API shows them, each with those of `tokens`
/// that are its own.
async fn shown(
    st: &AppState,
    org: &str,
    accounts: Vec<ServiceAccount>,
) -> Result<Vec<ServiceAccountDto>, ApiError> {
    flush_api_token_uses(st).await;
    let mut tokens: Vec<PrincipalToken> = match &st.api_tokens {
        Some(store) => store.list(org).await?,
        None => Vec::new(),
    };
    tokens.retain(|t| t.kind == PrincipalTokenKind::Service);
    let refs: Vec<&str> = accounts
        .iter()
        .flat_map(|a| {
            let gave = a.roles.iter().map(|r| r.given_by.as_str());
            [a.id.as_str(), a.created_by.as_str()]
                .into_iter()
                .chain(gave)
        })
        .chain(tokens.iter().map(|t| t.created_by.as_str()))
        .collect();
    let people = st.people(refs).await;
    let mut out = Vec::with_capacity(accounts.len());
    for a in accounts {
        let own: Vec<ApiTokenDto> = tokens
            .iter()
            .filter(|t| t.owner_subject == a.id)
            .map(|t| {
                let mut dto = ApiTokenDto::from(t.clone());
                crate::base::people::ShowsPeople::show(&mut dto, &people);
                dto
            })
            .collect();
        out.push(ServiceAccountDto {
            handle: a.handle(),
            contact: contact(st, org, &a.contact).await,
            created_by: people.handle(&a.created_by),
            created_at: a.created_at,
            disabled_at: a.disabled_at,
            roles: a
                .roles
                .iter()
                .map(|r| ServiceAccountRoleDto {
                    project: r.project.clone(),
                    role: r.role.min(MAX_SERVICE_ACCOUNT_ROLE).as_str().to_string(),
                    given_by: people.handle(&r.given_by),
                    given_at: r.given_at,
                })
                .collect(),
            last_used_at: own.iter().filter_map(|t| t.last_used_at).max(),
            tokens: own,
            id: a.id,
            name: a.name,
        });
    }
    Ok(out)
}

/// The service account as it is now.
async fn answer(change: &Change<'_>, id: &str) -> Result<ServiceAccountDto, ApiError> {
    let account = change.account(id).await?;
    let mut shown = shown(change.st, &change.org, vec![account]).await?;
    Ok(shown.remove(0))
}

/// Where a role is, as a sentence names it.
fn place(org: &str, project: Option<&str>) -> String {
    match project {
        Some(project) => format!("`{org}/{project}`"),
        None => format!("every repository of `{org}`"),
    }
}

/// The service accounts of an org, by name, each with its contact, its roles,
/// its tokens and when it was last used. Org admin.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/service-accounts",
    params(("org" = String, Path, description = "org")),
    summary = "An org's service accounts",
    responses(
        (status = 200, body = [ServiceAccountDto]),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "service accounts cannot be stored on this server")
    )
)]
pub(crate) async fn list_service_accounts(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<ServiceAccountDto>>, ApiError> {
    let (org, _) = administered_org(&st, &headers, &org, None, None).await?;
    let accounts = store(&st)?.service_accounts(&org).await?;
    Ok(Json(shown(&st, &org, accounts).await?))
}

/// Create a service account. It has no role and no token, so it can do
/// nothing yet. Org admin, in a signed-in browser, with a passkey.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/service-accounts",
    params(("org" = String, Path, description = "org")),
    request_body = CreateServiceAccountRequest,
    summary = "Create a service account (step-up)",
    responses(
        (status = 201, body = ServiceAccountDto),
        (status = 400, description = "a name that is empty, too long or has a character it may not have, a contact who is not a person or a group with access to the org, or a reserved org"),
        (status = 403, description = "not an org admin, `browser_session_required`, or `step_up_required`"),
        (status = 404, description = "service accounts cannot be stored on this server"),
        (status = 409, description = "the name was given out before")
    )
)]
pub(crate) async fn create_service_account(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    known: Option<Extension<KnownOrg>>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<CreateServiceAccountRequest>,
) -> Result<Response, ApiError> {
    let caller = authenticate(&st, &headers, Action::Administer).await?;
    if let Some(refused) = refuse_unless_browser(&caller, "A service account can be created") {
        return Ok(refused);
    }
    let op = &ops::SERVICE_ACCOUNT_CREATE;
    let change = Change::by_admin(&st, &headers, &org, known, op).await?;
    let store = store(&st)?;
    let name = service_account_name(&body.name).map_err(ApiError::BadRequest)?;
    let contact = change.contact(&body.contact).await?;
    let handle = service_account_handle(&change.org, &name);
    // Before the passkey, so nobody confirms what is then refused.
    if let Some(identities) = &st.identities {
        if !identities.by_handle(&handle).await?.is_empty() {
            return Err(ServiceAccountError::NameTaken(handle).into());
        }
    }
    guard
        .require(vec![format!("creates the service account `{handle}`")])
        .await?;
    note_org(st.connections.as_deref(), &change.org).await?;
    let detail = serde_json::json!({ "contact": contact });
    let event = change.event(&handle, guard.confirmation_id(), detail).await;
    let created = store
        .create_service_account(&change.org, &name, &contact, &event)
        .await?;
    let created = answer(&change, &created.id).await?;
    Ok((StatusCode::CREATED, Json(created)).into_response())
}

/// Change whom to ask about a service account. The contact gets no access
/// from it and gives it none. Org admin.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/service-accounts/{id}/contact",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the service account's id")
    ),
    request_body = ServiceAccountContactRequest,
    summary = "Change a service account's contact",
    responses(
        (status = 200, body = ServiceAccountDto),
        (status = 400, description = "a contact who is not a person or a group with access to the org"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such service account in the org")
    )
)]
pub(crate) async fn put_service_account_contact(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
    StrictJson(body): StrictJson<ServiceAccountContactRequest>,
) -> Result<Json<ServiceAccountDto>, ApiError> {
    let op = &ops::SERVICE_ACCOUNT_CONTACT_PUT;
    let change = Change::by_admin(&st, &headers, &org, None, op).await?;
    let account = change.account(&id).await?;
    let contact = change.contact(&body.contact).await?;
    if contact != account.contact {
        let detail = serde_json::json!({ "old": account.contact, "new": contact });
        let event = change.event(&account.handle(), None, detail).await;
        store(&st)?
            .set_service_account_contact(&change.org, &id, &contact, &event)
            .await?;
    }
    Ok(Json(answer(&change, &id).await?))
}

/// Give a service account a role on the org or on one repository of it. Only
/// `viewer` can be given. Org admin, in a signed-in browser, with a passkey.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/service-accounts/{id}/roles",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the service account's id")
    ),
    request_body = ServiceAccountRoleRequest,
    summary = "Give a service account a role (step-up)",
    responses(
        (status = 200, body = ServiceAccountDto),
        (status = 400, description = "a role a service account cannot have"),
        (status = 403, description = "not an org admin, `browser_session_required`, or `step_up_required`"),
        (status = 404, description = "no such service account in the org"),
        (status = 409, description = "the org has no such repository")
    )
)]
pub(crate) async fn give_service_account_role(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    known: Option<Extension<KnownOrg>>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
    StrictJson(body): StrictJson<ServiceAccountRoleRequest>,
) -> Result<Response, ApiError> {
    let caller = authenticate(&st, &headers, Action::Administer).await?;
    if let Some(refused) = refuse_unless_browser(&caller, "A service account can be given a role") {
        return Ok(refused);
    }
    let op = &ops::SERVICE_ACCOUNT_ROLE_GIVE;
    let change = Change::by_admin(&st, &headers, &org, known, op).await?;
    let account = change.account(&id).await?;
    let role = parse_role_name(&body.role)?;
    if role > MAX_SERVICE_ACCOUNT_ROLE {
        return Err(ApiError::BadRequest(format!(
            "a service account cannot be `{}`: it can only read, so the one role it can have is \
             `{}`",
            role.as_str(),
            MAX_SERVICE_ACCOUNT_ROLE.as_str()
        )));
    }
    let project = match body.project.filter(|p| !p.is_empty()) {
        Some(typed) => Some(
            stored_project_name(st.connections.as_deref(), &change.org, &typed)
                .await?
                .ok_or_else(|| {
                    ApiError::Conflict(format!("`{}` has no repository `{typed}`", change.org))
                })?,
        ),
        None => None,
    };
    if account
        .roles
        .iter()
        .any(|r| r.project == project && r.role == role)
    {
        guard.unchanged("the service account has that role");
    } else {
        let handle = account.handle();
        let place = place(&change.org, project.as_deref());
        guard
            .require(vec![format!("lets `{handle}` read {place}")])
            .await?;
        let detail = serde_json::json!({ "role": role.as_str(), "project": project });
        let event = change.event(&handle, guard.confirmation_id(), detail).await;
        let role = ServiceAccountRole {
            project,
            role,
            given_by: change.caller.principal.subject.clone(),
            given_at: event.at,
        };
        store(&st)?
            .give_service_account_role(&change.org, &id, &role, &event)
            .await?;
    }
    Ok(Json(answer(&change, &id).await?).into_response())
}

/// Take a role of a service account away. Its next request is judged without
/// it. Org admin.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/service-accounts/{id}/roles",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the service account's id"),
        ServiceAccountRoleQuery
    ),
    summary = "Remove a service account's role",
    responses(
        (status = 204, description = "removed"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such service account in the org, or it has no role there")
    )
)]
pub(crate) async fn remove_service_account_role(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
    Query(q): Query<ServiceAccountRoleQuery>,
) -> Result<StatusCode, ApiError> {
    let op = &ops::SERVICE_ACCOUNT_ROLE_REMOVE;
    let change = Change::by_admin(&st, &headers, &org, None, op).await?;
    let account = change.account(&id).await?;
    let project = q.project.filter(|p| !p.is_empty());
    let detail = serde_json::json!({ "project": project });
    let event = change.event(&account.handle(), None, detail).await;
    store(&st)?
        .remove_service_account_role(&change.org, &id, project.as_deref(), &event)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Refuse a service account's tokens from the next request on, until it is
/// enabled again. Org admin.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/service-accounts/{id}/disable",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the service account's id")
    ),
    summary = "Disable a service account",
    responses(
        (status = 200, body = ServiceAccountDto),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such service account in the org")
    )
)]
pub(crate) async fn disable_service_account(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<ServiceAccountDto>, ApiError> {
    let op = &ops::SERVICE_ACCOUNT_DISABLE;
    let change = Change::by_admin(&st, &headers, &org, None, op).await?;
    let account = change.account(&id).await?;
    let event = change
        .event(&account.handle(), None, serde_json::json!({}))
        .await;
    store(&st)?
        .set_service_account_disabled(&change.org, &id, true, &event)
        .await?;
    Ok(Json(answer(&change, &id).await?))
}

/// Accept a disabled service account's tokens again. Org admin, in a
/// signed-in browser, with a passkey.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/service-accounts/{id}/enable",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the service account's id")
    ),
    summary = "Enable a service account (step-up)",
    responses(
        (status = 200, body = ServiceAccountDto),
        (status = 403, description = "not an org admin, `browser_session_required`, or `step_up_required`"),
        (status = 404, description = "no such service account in the org")
    )
)]
pub(crate) async fn enable_service_account(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    known: Option<Extension<KnownOrg>>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let caller = authenticate(&st, &headers, Action::Administer).await?;
    if let Some(refused) = refuse_unless_browser(&caller, "A service account can be enabled") {
        return Ok(refused);
    }
    let op = &ops::SERVICE_ACCOUNT_ENABLE;
    let change = Change::by_admin(&st, &headers, &org, known, op).await?;
    let account = change.account(&id).await?;
    if account.disabled_at.is_none() {
        guard.unchanged("the service account is enabled");
    } else {
        let handle = account.handle();
        guard
            .require(vec![format!("lets the tokens of `{handle}` work again")])
            .await?;
        let event = change
            .event(&handle, guard.confirmation_id(), serde_json::json!({}))
            .await;
        store(&st)?
            .set_service_account_disabled(&change.org, &id, false, &event)
            .await?;
    }
    Ok(Json(answer(&change, &id).await?).into_response())
}

/// Delete a service account for good: its tokens are revoked and its roles
/// removed. Its name stays on what it did and is never given out again. Org
/// admin.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/service-accounts/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the service account's id")
    ),
    summary = "Delete a service account",
    responses(
        (status = 204, description = "deleted"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such service account in the org")
    )
)]
pub(crate) async fn delete_service_account(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let op = &ops::SERVICE_ACCOUNT_DELETE;
    let change = Change::by_admin(&st, &headers, &org, None, op).await?;
    let account = change.account(&id).await?;
    let event = change
        .event(&account.handle(), None, serde_json::json!({}))
        .await;
    store(&st)?
        .delete_service_account(&change.org, &id, &event)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Create a token of a service account for the public API. Its value is
/// returned **once**, here. What it may do is its operation list and the
/// service account's role at the time of each request, whichever allows less.
/// Org admin, in a signed-in browser, with a passkey for each token.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/service-accounts/{id}/tokens",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the service account's id")
    ),
    request_body = MintServiceAccountTokenRequest,
    summary = "Create a service account token - the plaintext is returned ONCE (step-up)",
    responses(
        (status = 201, body = MintedTokenDto),
        (status = 400, description = "a bad name or lifetime, no operation, or one a service account cannot use"),
        (status = 403, description = "not an org admin, `browser_session_required`, or `step_up_required`"),
        (status = 404, description = "no such service account in the org")
    )
)]
pub(crate) async fn mint_service_account_token(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    known: Option<Extension<KnownOrg>>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
    StrictJson(body): StrictJson<MintServiceAccountTokenRequest>,
) -> Result<Response, ApiError> {
    let caller = authenticate(&st, &headers, Action::Administer).await?;
    if let Some(refused) =
        refuse_unless_browser(&caller, "A service account's token can be created")
    {
        return Ok(refused);
    }
    let op = &ops::SERVICE_ACCOUNT_TOKEN_MINT;
    let change = Change::by_admin(&st, &headers, &org, known, op).await?;
    let account = change.account(&id).await?;
    let name = checked_token_name(&body.name)?;
    let lifetime = checked_expiry(&st, body.expires_in_days)?;
    let operations = token_operation_list(Some(body.operations))?.unwrap_or_default();
    if let Some(refused) = operations
        .iter()
        .find(|o| !SERVICE_ACCOUNT_OPERATIONS.contains(&o.as_str()))
    {
        return Err(ApiError::BadRequest(format!(
            "`operations` names `{refused}`, which a service account cannot use; it can use {}",
            SERVICE_ACCOUNT_OPERATIONS.join(", ")
        )));
    }
    let handle = account.handle();
    guard
        .require(vec![
            format!(
                "creates the token `{name}` of `{handle}`, for {} days",
                body.expires_in_days
            ),
            format!("it may use {}", operations.join(", ")),
        ])
        .await?;
    let token_id = Uuid::new_v4().to_string();
    let detail = serde_json::json!({
        "token": token_id,
        "name": name,
        "operations": operations,
        "expires_in_days": body.expires_in_days,
    });
    let event = change.event(&handle, guard.confirmation_id(), detail).await;
    let token = PrincipalToken {
        id: token_id,
        name: name.to_string(),
        owner_subject: account.id,
        scope: Scope::Org(change.org.clone()),
        role: MAX_SERVICE_ACCOUNT_ROLE,
        expires_at: event.at + lifetime,
        created_by: change.caller.principal.subject.clone(),
        created_at: event.at,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Service,
        operations: Some(operations),
        audience: None,
        oauth_client: None,
    };
    let value = new_token_value(SERVICE_ACCOUNT_TOKEN_PREFIX);
    store(&st)?
        .put_service_account_token(&token, &token.stored_hash(&value), &event)
        .await?;
    Ok(minted(&st, StatusCode::CREATED, value, token, None).await)
}
