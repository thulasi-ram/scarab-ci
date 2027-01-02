//! Roles: a repo's and an org's role bindings, a member's roles, the import
//! of bindings from the forge, and the Principal search that names a subject.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_engine::DbError;
use scarab_identity::Action;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::auth::org_people::OrgPeople;
use crate::auth::{authenticate, authorize_caller, Caller};
use crate::base::error::{ApiError, StrictJson};
use crate::base::forge::logged_call;
use crate::base::orgs::{
    canonical_org_of, note_org, rbac_scope, refuse_reserved_org, resolve_typed_subject,
    stored_project_name, typed_person, KnownOrg,
};
use crate::base::people;
use crate::state::AppState;

/// `PUT /v1/orgs/{org}/bindings` body — a native grant. `project` absent =
/// org-scoped (inherits down to every project of the org). A key it does
/// not name is 400: a misspelt `project` must not grant org-wide.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BindingRequest {
    /// The person: a handle (`github:alice`) or a Principal id.
    pub subject: String,
    /// `viewer` | `member` | `admin` | `owner`.
    pub role: String,
    #[serde(default)]
    pub project: Option<String>,
}

/// `DELETE /v1/orgs/{org}/bindings` query; a key it does not name is 400.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub(crate) struct BindingQuery {
    /// The person: a handle (`github:alice`) or a Principal id.
    subject: String,
    /// The repository the role is in, when it is not the org's.
    #[serde(default)]
    project: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BindingDto {
    /// The Principal's id: what a member's URL carries.
    pub id: String,
    /// The Principal's handle (`github:alice`): what people read and type.
    pub handle: String,
    pub role: String,
    /// Empty = org-scoped.
    pub project: String,
    /// The Principal's display name, when the identity store knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// `false` = created by a forge import and not signed into yet — the
    /// Members panel's "not signed in yet". Absent when the store does not
    /// know the subject.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claimed: Option<bool>,
    /// Who wrote the binding: `native` (granted in Scarab, which a forge
    /// re-sync never changes) or `import` (seeded from the forge's
    /// collaborators, which a re-sync refreshes or removes). Set on the org
    /// listing; absent on an import's response, which lists what the forge
    /// gave and not what each row holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// `POST /v1/repos/{org}/{repo}/bindings/import` body: the forge users whose
/// repo permissions to import as seed bindings. A key it does not name is
/// 400: a misspelt `subjects` must not re-sync everyone.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportBindingsRequest {
    /// Forge logins to import, as a filter over the collaborator list. Empty
    /// or absent = everyone, which is a re-sync.
    #[serde(default)]
    pub subjects: Vec<String>,
}

/// List an org's live bindings (org- and project-scoped). Administer.
#[utoipa::path(get, path = "/v1/orgs/{org}/bindings", params(("org" = String, Path, description = "org")), summary = "List an org's role bindings", responses((status = 200, body = [BindingDto]), (status = 403, description = "not an org admin")))]
pub(crate) async fn list_bindings(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<BindingDto>>, ApiError> {
    let (org, _) = administered_org(&st, &headers, &org, None, None).await?;
    let rbac = st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let bindings = rbac.bindings(&org).await.map_err(db_error)?;
    let people = st
        .people(bindings.iter().map(|(b, _)| b.subject.as_str()))
        .await;
    Ok(Json(
        bindings
            .into_iter()
            .map(|(b, origin)| binding_dto(&people, b, Some(origin)))
            .collect(),
    ))
}

/// One binding row as the API returns it, its person looked up in `people`.
fn binding_dto(
    people: &people::People,
    b: scarab_identity::Binding,
    origin: Option<scarab_identity::BindingOrigin>,
) -> BindingDto {
    let person = people.person(&b.subject);
    BindingDto {
        claimed: people.get(&b.subject).map(|r| r.claimed_at.is_some()),
        id: person.id,
        handle: person.handle,
        display_name: person.display_name,
        origin: origin.map(|o| {
            match o {
                scarab_identity::BindingOrigin::Native => "native",
                scarab_identity::BindingOrigin::Import => "import",
            }
            .to_string()
        }),
        role: b.role.as_str().to_string(),
        project: match b.scope {
            scarab_identity::Scope::Org(_) => String::new(),
            scarab_identity::Scope::Project { name, .. } => name,
        },
    }
}

/// `GET /v1/orgs/{org}/members/{id}`: one person and the roles they hold in
/// the org. The member page reads this by the Principal's id.
#[derive(Debug, Serialize, ToSchema)]
pub struct MemberDto {
    pub id: String,
    pub handle: String,
    pub display_name: Option<String>,
    /// `false` = created by a forge import, not signed into yet. Absent
    /// when no identity store knows them.
    pub claimed: Option<bool>,
    /// Their bindings in the org, org scope first, then by repository.
    pub bindings: Vec<BindingDto>,
    /// The role they hold on all orgs (`viewer` | `admin`), this one among
    /// them; absent = none.
    pub all_orgs_role: Option<String>,
}

/// One member of an org, by Principal id (ADR-0080 §5). Administer. A
/// Principal with no binding in the org is still returned, with no
/// bindings, so the page can say so; an id no Principal holds is a 404.
#[utoipa::path(get, path = "/v1/orgs/{org}/members/{id}", summary = "One member of an org and their roles", params(("org" = String, Path, description = "org"), ("id" = String, Path, description = "the Principal's id")), responses((status = 200, body = MemberDto), (status = 403, description = "not an org admin"), (status = 404, description = "no such Principal")))]
pub(crate) async fn get_member(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<MemberDto>, ApiError> {
    let (org, _) = administered_org(&st, &headers, &org, None, None).await?;
    let rbac = st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let record = match st.identities.as_ref() {
        Some(store) => Some(
            store
                .principal(&id)
                .await
                .map_err(ApiError::from)?
                .ok_or(ApiError::NotFound)?,
        ),
        None => None,
    };
    let bindings = rbac.bindings(&org).await.map_err(db_error)?;
    let people = st.people([id.as_str()]).await;
    let mut mine: Vec<BindingDto> = bindings
        .into_iter()
        .filter(|(b, _)| b.subject == id)
        .map(|(b, origin)| binding_dto(&people, b, Some(origin)))
        .collect();
    mine.sort_by(|a, b| a.project.cmp(&b.project));
    if record.is_none() && mine.is_empty() {
        return Err(ApiError::NotFound);
    }
    let all_orgs_role = rbac.all_orgs_role_of(&id).await.map_err(db_error)?;
    let person = people.person(&id);
    Ok(Json(MemberDto {
        id: person.id,
        handle: person.handle,
        display_name: person.display_name,
        claimed: record.map(|r| r.claimed_at.is_some()),
        bindings: mine,
        all_orgs_role: all_orgs_role.map(|r| r.as_str().to_string()),
    }))
}

/// Write one role change `caller` asked for, or say why it is refused. Nobody
/// grants, changes or revokes a role above the one they hold in `scope`
/// themselves (an API token: above its ceiling), and an org never loses its
/// only Owner. The store reads the caller's role as it writes, so a caller
/// demoted since the request was authorized is refused.
async fn change_role(
    st: &AppState,
    caller: &Caller,
    subject: String,
    scope: scarab_identity::Scope,
    to: Option<scarab_identity::Role>,
) -> Result<StatusCode, ApiError> {
    use scarab_identity::RoleChangeOutcome;
    let rbac = st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let by = caller.role_changer(&scope).ok_or(ApiError::Forbidden)?;
    let change = scarab_identity::RoleChange {
        subject,
        scope,
        to,
        by,
        at: st.clock.now().await.0,
    };
    let place = match &change.scope {
        scarab_identity::Scope::Org(org) => org.clone(),
        scarab_identity::Scope::Project { org, name } => format!("{org}/{name}"),
    };
    let outcome = rbac.change_role(&change).await.map_err(db_error)?;
    // A refusal that names the person reads their handle: the request may
    // have named them by id. When the lookup fails it says "this person"
    // instead of the id.
    let person = match outcome {
        RoleChangeOutcome::HoldsHigherRole { .. } | RoleChangeOutcome::LastOwner => {
            let subject = change.subject.as_str();
            let handle = st.people([subject]).await.handle(subject);
            if scarab_identity::is_principal_id(&handle) {
                "this person".to_string()
            } else {
                format!("`{handle}`")
            }
        }
        _ => String::new(),
    };
    match outcome {
        RoleChangeOutcome::Changed => Ok(StatusCode::NO_CONTENT),
        RoleChangeOutcome::NotAnAdmin => Err(ApiError::Forbidden),
        RoleChangeOutcome::OwnRoleThroughAllOrgs => Err(ApiError::Denied(format!(
            "you are an Admin of `{place}` through your role on all orgs, so you cannot give \
             yourself a role there: ask somebody who is an Admin of it"
        ))),
        RoleChangeOutcome::GrantsHigherRole { own } => {
            let own = own.as_str();
            Err(ApiError::Denied(format!(
                "you act as `{own}` in `{place}`, so the highest role you can grant there is \
                 `{own}`"
            )))
        }
        RoleChangeOutcome::HoldsHigherRole { own, held } => Err(ApiError::Denied(format!(
            "{person} is `{}` in `{place}` and you act as `{}` there: you cannot change or \
             revoke a role above your own",
            held.as_str(),
            own.as_str()
        ))),
        RoleChangeOutcome::LastOwner => Err(ApiError::Conflict(format!(
            "{person} is the only owner of `{place}`: make someone else an owner first"
        ))),
    }
}

/// A role store's failure: a 500, which a client may try again. A person who
/// was removed meanwhile is a 409.
fn db_error(e: scarab_identity::IdentityError) -> ApiError {
    match e {
        scarab_identity::IdentityError::AccessRemoved | scarab_identity::IdentityError::Busy => {
            e.into()
        }
        failed => ApiError::Db(DbError::Other(failed.to_string())),
    }
}

/// The org `typed` names ([`canonical_org_of`]; `known` when the step-up guard
/// has read it), and the caller, who administers it or `repo` in it. The
/// credential is checked before the org list is read, and the authority on
/// the org the server knows: a role is never written to, or read from, an org
/// that is only another spelling of a known one.
pub(super) async fn administered_org(
    st: &AppState,
    headers: &HeaderMap,
    typed: &str,
    known: Option<Extension<KnownOrg>>,
    repo: Option<&str>,
) -> Result<(String, Caller), ApiError> {
    let caller = authenticate(st, headers, Action::Administer).await?;
    let org = match known {
        Some(Extension(KnownOrg(org))) => org,
        None => canonical_org_of(st.connections.as_deref(), typed).await?,
    };
    let scope = rbac_scope(&org, repo);
    authorize_caller(st, &caller, Action::Administer, Some(&scope)).await?;
    Ok((org, caller))
}

/// Natively grant `subject` a role in the org (or one of its projects; the
/// project named ignoring ASCII case, 409 when the org has none of the name),
/// replacing the one they hold there. [`change_role`] says who may.
/// Native bindings are authoritative — no import ever overwrites them.
#[utoipa::path(put, path = "/v1/orgs/{org}/bindings", params(("org" = String, Path, description = "org")), summary = "Natively grant a role", request_body = BindingRequest, responses((status = 204, description = "granted"), (status = 400, description = "a reserved org name"), (status = 409, description = "the org has no such project, or the change would leave the org without an owner")))]
pub(crate) async fn put_binding(
    State(st): State<AppState>,
    headers: HeaderMap,
    known: Option<Extension<KnownOrg>>,
    Path(org): Path<String>,
    StrictJson(req): StrictJson<BindingRequest>,
) -> Result<StatusCode, ApiError> {
    let (org, caller) = administered_org(&st, &headers, &org, known, None).await?;
    // `_forge` and the other `_` names hold Scarab's own records, not
    // people (flow audit 0.14.0 L32).
    refuse_reserved_org(&org, "hold a role binding")?;
    if st.rbac.is_none() {
        return Err(ApiError::NotFound);
    }
    if req.subject.is_empty() {
        return Err(ApiError::BadRequest("subject is required".into()));
    }
    // A Project is named ignoring ASCII case and stored as it is spelled
    // (flow audit 0.14.0 M7); a name that is no Project of the org is
    // refused, since the binding would be listed and grant nothing.
    let scope = match req.project.filter(|p| !p.is_empty()) {
        Some(typed) => {
            let name = stored_project_name(st.connections.as_deref(), &org, &typed)
                .await?
                .ok_or_else(|| {
                    ApiError::Conflict(format!(
                        "`{org}` has no project `{typed}`; enable its repository on the \
                         org's Repositories page first, or check the name"
                    ))
                })?;
            scarab_identity::Scope::Project { org, name }
        }
        None => scarab_identity::Scope::Org(org),
    };
    let subject = resolve_typed_subject(st.identities.as_deref(), &req.subject).await?;
    let role = crate::api::auth::parse_role_name(&req.role)?;
    note_org(st.connections.as_deref(), scope.org()).await?;
    change_role(&st, &caller, subject, scope, Some(role)).await
}

/// `GET /v1/orgs/{org}/principals?q=` query.
#[derive(Debug, Deserialize)]
pub(crate) struct PrincipalQuery {
    #[serde(default)]
    q: String,
}

/// One linked identity of a [`PrincipalDto`].
#[derive(Debug, Serialize, ToSchema)]
pub struct PrincipalIdentityDto {
    pub provider: String,
    /// The person's handle there today (login / email) — display only.
    pub handle: String,
}

impl From<scarab_identity::ProviderIdentity> for PrincipalIdentityDto {
    fn from(i: scarab_identity::ProviderIdentity) -> Self {
        PrincipalIdentityDto {
            provider: i.provider,
            handle: i.handle,
        }
    }
}

/// A Principal, as the grant/approver typeahead offers it.
#[derive(Debug, Serialize, ToSchema)]
pub struct PrincipalDto {
    /// The Principal's id: what a grant or an approver entry
    /// stores, and what a URL carries.
    pub id: String,
    /// What a grant or an approver entry is typed as.
    pub handle: String,
    pub display_name: Option<String>,
    /// `false` = created by a forge import, not signed into yet.
    pub claimed: bool,
    pub identities: Vec<PrincipalIdentityDto>,
}

/// Search Principals for the grant/approver typeahead (ADR-0069 §3).
/// Administer-gated and capped. Only the people the org knows are searched:
/// those who hold a role in it, whom the forge listed as its members, or who
/// opened it in the last 90 days. A person known only to another org on the
/// same server is not found by a prefix or a name fragment.
///
/// An exact handle (matched as a typed grant subject is, ignoring case when
/// no handle matches exactly) still finds anyone, so an admin can grant a
/// role to someone who has signed in but never opened the org. Outside the
/// org that person is returned by id and handle only: no display name and
/// no linked accounts.
#[utoipa::path(get, path = "/v1/orgs/{org}/principals", summary = "Search users for a grant or approver entry", params(("org" = String, Path, description = "org"), ("q" = String, Query, description = "handle prefix, or a display-name fragment, among the people the org knows; an exact handle finds anyone")), responses((status = 200, body = [PrincipalDto]), (status = 403, description = "not an org admin")))]
pub(crate) async fn search_principals(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    axum::extract::Query(q): axum::extract::Query<PrincipalQuery>,
) -> Result<Json<Vec<PrincipalDto>>, ApiError> {
    let (org, _) = administered_org(&st, &headers, &org, None, None).await?;
    let store = st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let q = q.q.trim();
    if q.is_empty() {
        return Ok(Json(Vec::new()));
    }
    let store_err = |e: scarab_identity::IdentityError| ApiError::from(e);
    let among = OrgPeople::everyone(&st, &org).await?.ids();
    let mut found = store
        .search(q, &among, PRINCIPAL_SEARCH_LIMIT)
        .await
        .map_err(store_err)?;
    // An exact handle the prefix search left out: someone outside the org,
    // or (rarely) one past the limit.
    let exact: Vec<_> = store
        .by_handle(q)
        .await
        .map_err(store_err)?
        .into_iter()
        .filter(|p| p.kind == scarab_identity::PrincipalKind::Person)
        .filter(|p| p.merged_into.is_none() && !found.iter().any(|m| m.id == p.id))
        .collect();
    let inside: Vec<String> = exact
        .iter()
        .filter(|p| among.contains(&p.id))
        .map(|p| p.id.clone())
        .collect();
    let mut linked = store.identities_of_many(&inside).await.map_err(store_err)?;
    let first: Vec<scarab_identity::PrincipalMatch> = exact
        .into_iter()
        .map(|p| {
            let known = inside.contains(&p.id);
            scarab_identity::PrincipalMatch {
                identities: if known {
                    linked.remove(&p.id).unwrap_or_default()
                } else {
                    Vec::new()
                },
                display_name: if known { p.display_name } else { None },
                claimed: p.claimed_at.is_some(),
                handle: p.handle,
                id: p.id,
            }
        })
        .collect();
    found.splice(0..0, first);
    found.truncate(PRINCIPAL_SEARCH_LIMIT);
    Ok(Json(
        found
            .into_iter()
            .map(|m| PrincipalDto {
                id: m.id,
                handle: m.handle,
                display_name: m.display_name,
                claimed: m.claimed,
                identities: m
                    .identities
                    .into_iter()
                    .map(PrincipalIdentityDto::from)
                    .collect(),
            })
            .collect(),
    ))
}

/// A typeahead shows a handful; more is enumeration, not search.
const PRINCIPAL_SEARCH_LIMIT: usize = 20;

/// Natively revoke `subject`'s binding at the scope — a durable tombstone a
/// later forge import cannot resurrect. [`change_role`] says who may.
#[utoipa::path(delete, path = "/v1/orgs/{org}/bindings", params(("org" = String, Path, description = "org"), BindingQuery), summary = "Natively revoke a role - a durable tombstone", responses((status = 204, description = "revoked"), (status = 409, description = "they are the org's only owner")))]
pub(crate) async fn delete_binding(
    State(st): State<AppState>,
    headers: HeaderMap,
    known: Option<Extension<KnownOrg>>,
    Path(org): Path<String>,
    axum::extract::Query(q): axum::extract::Query<BindingQuery>,
) -> Result<StatusCode, ApiError> {
    let (org, caller) = administered_org(&st, &headers, &org, known, None).await?;
    if st.rbac.is_none() {
        return Err(ApiError::NotFound);
    }
    // The Project as stored when the org has it, else as typed, so a
    // binding left by a Project since removed can still be revoked. The
    // store matches the name ignoring ASCII case either way.
    let scope = match q.project.filter(|p| !p.is_empty()) {
        Some(typed) => {
            let name = stored_project_name(st.connections.as_deref(), &org, &typed)
                .await?
                .unwrap_or(typed);
            scarab_identity::Scope::Project { org, name }
        }
        None => scarab_identity::Scope::Org(org),
    };
    // A handle or an id (ADR-0080 §2); the row is keyed by the id.
    let subject = typed_person(st.identities.as_deref(), &q.subject).await?.id;
    change_role(&st, &caller, subject, scope, None).await
}

/// Import the repo's forge collaborators as **seed** bindings (ADR-0049,
/// re-founded on pinned identities by ADR-0069 §5): admin→Admin, write→Member,
/// read→Viewer, none→skipped.
///
/// Each collaborator is resolved by the forge's **immutable** user id through
/// the login provider that IS this forge (`forge_url` = the connection's
/// `base_url`). Someone nobody has signed in as yet becomes an unclaimed
/// Principal holding exactly that identity — so whoever later signs in with
/// that forge account claims these roles, and a stranger who takes over the
/// login does not.
///
/// With no `subjects` filter this is a **re-sync**: an import row at this
/// Project for someone the forge no longer lists is deleted. Only on a complete
/// listing — any failed page fails the call and writes nothing. The highest
/// role it writes is Admin at the Project, which the caller must hold to call
/// it, so it cannot give anyone more than the caller has. Native grants
/// and native revokes are never touched, and authorization keeps reading only
/// native storage: the forge is consulted here, not on the authz hot path.
#[utoipa::path(post, path = "/v1/repos/{org}/{repo}/bindings/import", params(("org" = String, Path, description = "repo owner"), ("repo" = String, Path, description = "repo name")), summary = "Seed (and re-sync) bindings from forge collaborators", request_body = ImportBindingsRequest, responses((status = 200, body = [BindingDto]), (status = 409, description = "no login provider is associated with this repo's forge, or the org's last connection was removed meanwhile"), (status = 501, description = "the forge adapter cannot list collaborators")))]
pub(crate) async fn import_bindings(
    State(st): State<AppState>,
    headers: HeaderMap,
    known: Option<Extension<KnownOrg>>,
    Path((org, repo)): Path<(String, String)>,
    StrictJson(req): StrictJson<ImportBindingsRequest>,
) -> Result<Json<Vec<BindingDto>>, ApiError> {
    let (org, _) = administered_org(&st, &headers, &org, known, Some(&repo)).await?;
    let scope = rbac_scope(&org, Some(&repo));
    let rbac = st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let identities = st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let forge = st
        .forge
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no forge configured".into()))?;
    let connections = st
        .connections
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no forge connections configured".into()))?;
    let repo_ref = scarab_forge::RepoRef {
        owner: org.clone(),
        name: repo.clone(),
    };

    // Which forge serves this repo, and which login provider's identities are
    // accounts on it.
    let resolved = connections
        .resolve(&repo_ref)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::BadRequest(format!("{org}/{repo} is not bound to a forge connection"))
        })?;
    let base_url = resolved.connection.base_url.trim_end_matches('/');
    let provider = st
        .oauth_providers
        .iter()
        .find(|p| p.forge_url() == Some(base_url))
        .ok_or_else(|| {
            ApiError::Conflict(format!(
                "no login provider is associated with the forge at {base_url}, so imported \
                 roles could never be signed into or linked. Set SCARAB_OAUTH_FORGE_URL (or `forge_url` \
                 on a SCARAB_OAUTH_PROVIDERS entry) to {base_url} on the provider whose \
                 accounts are this forge's (ADR-0069)"
            ))
        })?;

    let listed = match forge.list_collaborators(&repo_ref).await {
        Ok(people) => people,
        Err(scarab_forge::ForgeError::Unsupported(what)) => {
            return Err(ApiError::NotImplemented(format!(
                "this forge adapter does not support {what}"
            )))
        }
        Err(e) => {
            return Err(ApiError::BadRequest(logged_call(
                &e,
                "read the repository's collaborators",
            )))
        }
    };
    let filtered = !req.subjects.is_empty();
    let now = st.clock.now().await.0;
    let mut seeds: Vec<(String, scarab_identity::Role)> = Vec::new();
    for c in &listed {
        if filtered
            && !req
                .subjects
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&c.login))
        {
            continue;
        }
        let role = if c.permissions.admin {
            scarab_identity::Role::Admin
        } else if c.permissions.write {
            scarab_identity::Role::Member
        } else if c.permissions.read {
            scarab_identity::Role::Viewer
        } else {
            continue; // listed, but no access — nothing to seed
        };
        let identity = scarab_identity::ProviderIdentity {
            provider: provider.provider_id().to_string(),
            external_id: c.external_id.clone(),
            handle: c.login.clone(),
            email: None,
            email_verified: false,
            display_name: None,
        };
        let person = identities
            .pin(
                &identity,
                &provider.base_handle_for_forge_account(&identity),
                provider.placeholder_rule(),
                now,
            )
            .await
            .map_err(ApiError::from)?;
        let principal = person.id;
        match seeds.iter_mut().find(|(s, _)| *s == principal) {
            Some((_, r)) => *r = (*r).max(role),
            None => seeds.push((principal, role)),
        }
    }
    // Prune only on an unfiltered, non-empty listing: a filter is not a claim
    // about everyone else, and an empty list from a forge that always lists at
    // least the repo's owner is a broken answer, not a mass offboarding.
    let prune = !filtered && !listed.is_empty();
    rbac.import_seeds(&scope, provider.provider_id(), &seeds, prune)
        .await
        .map_err(|e| match e {
            scarab_identity::IdentityError::Conflict(why) => ApiError::Conflict(why),
            e => ApiError::from(e),
        })?;
    let people = st.people(seeds.iter().map(|(s, _)| s.as_str())).await;
    Ok(Json(
        seeds
            .into_iter()
            // The import gave a removed person nothing.
            .filter(|(s, _)| people.get(s).is_none_or(|p| p.removed_at.is_none()))
            .map(|(subject, role)| {
                binding_dto(
                    &people,
                    scarab_identity::Binding {
                        subject,
                        scope: scope.clone(),
                        role,
                    },
                    None,
                )
            })
            .collect(),
    ))
}
