//! API tokens (ADR-0049 amendment): the credential a machine can hold.
//! Minting an org token, a token of one's own and a personal token, listing
//! them, and revoking them.
//!
//! Every client surface for one already existed: `scarab-cli` takes `--token`
//! / `SCARAB_TOKEN` and sends a Bearer header, and `authenticate` exempts
//! Bearer from CSRF because such a caller presents its credential explicitly.
//! What was missing was a credential that is not a 24h browser session id.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use scarab_identity::{Action, Principal};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::roles::live_role_in;
use crate::auth::tokens::token_owner_roles;
use crate::auth::{authenticate, authorize_scoped, Caller};
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::note_org;
use crate::base::people;
use crate::state::flush_api_token_uses;
use crate::state::AppState;
use crate::step_up;

/// `POST /v1/orgs/{org}/tokens` body. Every field is required on purpose: a
/// credential with no verb and no expiry is the shape this repo already learned
/// not to mint twice. A key it does not name is 400: a misspelt `project` or
/// `operations` must not mint a wider token.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MintTokenRequest {
    /// Human label — what makes the token revocable in practice. "demo
    /// keepalive", "amy's laptop".
    pub name: String,
    /// Project within the org to scope the token to. Absent = the whole org,
    /// inheriting down to its projects exactly as an org binding does.
    #[serde(default)]
    pub project: Option<String>,
    /// The **ceiling**: `viewer` | `member` | `admin` | `owner`. Never more than
    /// the minter holds in this scope, and capped again at each request by what
    /// the owner holds *then*.
    pub role: String,
    /// Lifetime in days, `1..=365`. No default and no "never".
    pub expires_in_days: u32,
    /// The ApiOperations the token may use (`run.read`, `step.logs.read`,
    /// `repo.dispatch`, …). Absent: every operation its role and scope
    /// allow. Present: every other request is refused. At least one, each
    /// an operation an API token can perform.
    #[serde(default)]
    pub operations: Option<Vec<String>>,
}

/// `POST /v1/me/tokens` body: [`MintTokenRequest`] plus the org, which the
/// personal route cannot take from its path. Unknown keys are 400, as there.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MintOwnTokenRequest {
    /// The org the token is scoped to (or the org of its project).
    pub org: String,
    /// Human label — what makes the token revocable in practice.
    pub name: String,
    /// Project within the org to scope the token to. Absent = the whole org.
    #[serde(default)]
    pub project: Option<String>,
    /// The **ceiling**: `viewer` | `member` | `admin` | `owner`, never more
    /// than the caller holds in this scope.
    pub role: String,
    /// Lifetime in days, `1..=365`.
    pub expires_in_days: u32,
    /// The ApiOperations the token may use; absent for every operation its
    /// role and scope allow. See [`MintTokenRequest::operations`].
    #[serde(default)]
    pub operations: Option<Vec<String>>,
}

/// The mint response — the **only** place the plaintext ever appears.
#[derive(Debug, Serialize, ToSchema)]
pub struct MintedTokenDto {
    /// The credential. Returned once, here. Scarab keeps only its SHA-256, so
    /// this exact string cannot be recovered from the database, from a backup,
    /// or by any later API call: a lost token is re-minted, never re-read.
    pub token: String,
    /// The token's record, for immediate display in the list it just joined.
    pub record: ApiTokenDto,
}

/// One issued token, as the API describes it — record only, never the secret.
#[derive(Debug, Serialize, ToSchema)]
pub struct ApiTokenDto {
    pub id: String,
    pub name: String,
    /// The id of the Principal who holds the token and whose live authority
    /// bounds it.
    pub owner_subject: String,
    /// That Principal, as people read it.
    pub owner: people::PersonDto,
    pub org: String,
    /// `None` for an org-scoped token.
    pub project: Option<String>,
    /// The granted ceiling, not the effective role — what the token can do
    /// depends on what its owner holds at the moment of each request.
    pub role: String,
    /// Who minted it: a Principal's handle.
    pub created_by: String,
    /// Unix-ms.
    pub created_at: i64,
    /// Unix-ms.
    pub expires_at: i64,
    /// Unix-ms of the last request that presented it, written back at most once
    /// a minute. `None` means it has never been used.
    pub last_used_at: Option<i64>,
    /// How many requests have presented it. Approximate: calls are counted in
    /// memory and written in batches, so the count can lag by up to a minute,
    /// and a server that stops loses the calls it had not written yet.
    pub use_count: u64,
    /// Unix-ms revocation, or `None` while it is live.
    pub revoked_at: Option<i64>,
    /// `issued`: a token a person minted (an API token).
    pub kind: String,
    /// The ApiOperations it may use. `None`: every operation its role and
    /// scope allow.
    pub operations: Option<Vec<String>>,
}

impl From<scarab_identity::ApiToken> for ApiTokenDto {
    fn from(t: scarab_identity::ApiToken) -> Self {
        let (org, project) = match &t.scope {
            scarab_identity::Scope::Org(org) => (org.clone(), None),
            scarab_identity::Scope::Project { org, name } => (org.clone(), Some(name.clone())),
        };
        Self {
            id: t.id,
            name: t.name,
            owner: people::PersonDto {
                id: t.owner_subject.clone(),
                handle: t.owner_subject.clone(),
                display_name: None,
            },
            owner_subject: t.owner_subject,
            org,
            project,
            role: t.role.as_str().to_string(),
            created_by: t.created_by,
            created_at: t.created_at,
            expires_at: t.expires_at,
            last_used_at: t.last_used_at,
            use_count: t.use_count,
            revoked_at: t.revoked_at,
            kind: t.kind.as_str().to_string(),
            operations: t.operations,
        }
    }
}

impl people::ShowsPeople for ApiTokenDto {
    fn refs(&self) -> Vec<&str> {
        vec![&self.owner_subject, &self.created_by]
    }
    fn show(&mut self, people: &people::People) {
        self.owner = people.person(&self.owner_subject);
        people.show_one(&mut self.created_by);
    }
}

impl people::ShowsPeople for MintedTokenDto {
    fn refs(&self) -> Vec<&str> {
        self.record.refs()
    }
    fn show(&mut self, people: &people::People) {
        self.record.show(people);
    }
}

const MS_PER_DAY: i64 = 24 * 60 * 60 * 1000;

/// Mint a personal API token: owned by the caller, scoped to `org` (or one of
/// its projects). Kept for clients built before `POST /v1/me/tokens`; it does
/// exactly what that route does, with the org taken from the path.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/tokens",
    params(("org" = String, Path, description = "org the token is scoped to")),
    request_body = MintTokenRequest,
    summary = "Mint a personal API token in an org - the plaintext is returned ONCE",
    responses(
        (status = 201, body = MintedTokenDto),
        (status = 400, description = "bad role, name, or lifetime, or the role exceeds the minter's"),
        (status = 403, description = "the caller holds no role in the target scope, or is itself a token"),
        (status = 404, description = "API tokens not configured")
    )
)]
pub(crate) async fn mint_api_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(req): StrictJson<MintTokenRequest>,
) -> Result<Response, ApiError> {
    mint_personal_token(&st, &headers, org, req).await
}

/// Mint a personal API token: owned by the caller, scoped to one org or one
/// project, with a role ceiling no higher than the caller holds there. The
/// plaintext is returned **once**, here.
#[utoipa::path(
    post,
    path = "/v1/me/tokens",
    request_body = MintOwnTokenRequest,
    summary = "Mint a personal API token - the plaintext is returned ONCE",
    responses(
        (status = 201, body = MintedTokenDto),
        (status = 400, description = "bad role, name, or lifetime, or the role exceeds the minter's"),
        (status = 403, description = "the caller holds no role in the target scope, or is itself a token"),
        (status = 404, description = "API tokens not configured")
    )
)]
pub(crate) async fn mint_own_api_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    StrictJson(req): StrictJson<MintOwnTokenRequest>,
) -> Result<Response, ApiError> {
    let MintOwnTokenRequest {
        org,
        name,
        project,
        role,
        expires_in_days,
        operations,
    } = req;
    if org.trim().is_empty() {
        return Err(ApiError::BadRequest("token `org` must not be empty".into()));
    }
    mint_personal_token(
        &st,
        &headers,
        org,
        MintTokenRequest {
            name,
            project,
            role,
            expires_in_days,
            operations,
        },
    )
    .await
}

/// The one mint path behind both routes. Any human may mint a token for
/// themselves, up to the role they hold in its scope; there is no separate
/// "may issue tokens" permission yet (the org issuance policy is not built).
async fn mint_personal_token(
    st: &AppState,
    headers: &HeaderMap,
    org: String,
    req: MintTokenRequest,
) -> Result<Response, ApiError> {
    let store = st.api_tokens.as_ref().ok_or(ApiError::NotFound)?.clone();
    let scope = match req.project.as_deref().filter(|p| !p.is_empty()) {
        Some(project) => scarab_identity::Scope::Project {
            org: org.clone(),
            name: project.to_string(),
        },
        None => scarab_identity::Scope::Org(org.clone()),
    };

    let caller = authenticate(st, headers, Action::Write).await?;
    // A token may not mint tokens. Without this, "every token expires" is a
    // story rather than a property: a token could mint its own successor
    // forever, and the expiry that makes this credential safe to hand to a
    // machine would bound nothing at all. Issuance stays an act a human
    // performs.
    if caller.grant.is_some() {
        return Err(ApiError::Forbidden);
    }

    let name = req.name.trim();
    if name.is_empty() {
        return Err(ApiError::BadRequest(
            "token `name` must not be empty".into(),
        ));
    }
    if req.expires_in_days == 0 || req.expires_in_days > scarab_identity::MAX_API_TOKEN_DAYS {
        return Err(ApiError::BadRequest(format!(
            "`expires_in_days` must be 1..={} — a token with no expiry is the one shape this credential must never take",
            scarab_identity::MAX_API_TOKEN_DAYS
        )));
    }
    let role = crate::api::auth::parse_role_name(&req.role)?;
    let operations = token_operation_list(req.operations)?;

    // Least privilege, enforced at mint: the grant may not exceed what the
    // minter holds in this scope. The easy implementation — clone the minter's
    // principal into the row, exactly as `sessions` denormalises it — is
    // precisely the one that yields permanent Owner credentials nobody can
    // scope down afterwards.
    //
    // Bounded by what the TOKEN will be able to re-derive per request — see
    // `token_owner_roles` — not by what the minter's session happens to carry.
    // The two differ, and using the session's view here would mint credentials
    // that pass this check and then hold nothing at all: a minter whose only
    // authority is a login-time snapshot is told so HERE, with the fix in the
    // message, instead of walking away with a dead token.
    let owner_view = Principal {
        subject: caller.principal.subject.clone(),
        handle: String::new(),
        display_name: None,
        roles: token_owner_roles(st, &caller.principal.subject).await,
    };
    match live_role_in(st, &owner_view, &scope).await? {
        Some(held) if held >= role => {}
        Some(held) => {
            return Err(ApiError::BadRequest(format!(
                "cannot mint a `{}` token: you hold `{}` in this scope, and a token may not exceed its minter",
                role.as_str(),
                held.as_str()
            )))
        }
        // Someone whose session snapshot administers everything (the C1
        // bootstrap owner before any binding exists) is told how to fix it.
        None if caller.may_globally(Action::Administer) => {
            return Err(ApiError::BadRequest(
                "cannot mint a token here: you hold no role binding in this scope — grant yourself one on the org or project first (PUT /v1/orgs/{org}/bindings)".into(),
            ))
        }
        // Everyone else holds nothing here, and that is a refusal.
        None => return Err(ApiError::Forbidden),
    }

    let now = st.clock.now().await.0;
    // The random half of minting lives HERE, at the composition root: a CSPRNG
    // is I/O, so `scarab-identity` — which owns the hash and the authority math
    // — cannot mint a token it is able to verify (ADR-0031).
    let plaintext = format!(
        "{}{}",
        scarab_identity::API_TOKEN_PREFIX,
        random_token_secret()
    );
    let token = scarab_identity::ApiToken {
        id: Uuid::new_v4().to_string(),
        name: name.to_string(),
        owner_subject: caller.principal.subject.clone(),
        scope,
        role,
        expires_at: now + i64::from(req.expires_in_days) * MS_PER_DAY,
        created_by: caller.principal.subject.clone(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: scarab_identity::PrincipalTokenKind::Issued,
        operations,
        audience: None,
        oauth_client: None,
    };
    note_org(st.connections.as_deref(), token.scope.org()).await?;
    store
        .put(&token, &token.stored_hash(&plaintext))
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    Ok((
        StatusCode::CREATED,
        Json(
            people::shown(
                st.identities.as_deref(),
                MintedTokenDto {
                    token: plaintext,
                    record: ApiTokenDto::from(token),
                },
            )
            .await,
        ),
    )
        .into_response())
}

/// The operation list a mint asked for, checked (ADR-0086 §6): `None` stays
/// `None` (no list). A list must name at least one operation, each an
/// ApiOperation of the route table that an API token can perform; it is
/// stored sorted, each id once.
fn token_operation_list(requested: Option<Vec<String>>) -> Result<Option<Vec<String>>, ApiError> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    if requested.is_empty() {
        return Err(ApiError::BadRequest(
            "`operations` must name at least one operation; leave it out for a token that may \
             use every operation its role allows"
                .into(),
        ));
    }
    let mut out: Vec<String> = Vec::with_capacity(requested.len());
    for id in requested {
        let Some(op) = step_up::ops::by_id(&id) else {
            return Err(ApiError::BadRequest(format!(
                "`operations` names `{id}`, which is not an operation"
            )));
        };
        if op.machine != step_up::ops::StepUpMachineUse::Requestable {
            return Err(ApiError::BadRequest(format!(
                "`operations` names `{id}`, which an API token can never perform"
            )));
        }
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out.sort();
    Ok(Some(out))
}

/// 32 bytes of CSPRNG, base64url without padding — a high-entropy bearer
/// secret, not a password, which is why the store hashes it with a plain digest
/// rather than stretching it.
fn random_token_secret() -> String {
    use base64::Engine as _;
    use rand::RngCore as _;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The order of the org's token list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenSort {
    /// Most recently used first; never-used tokens last.
    #[default]
    LastUsed,
    /// Most calls first.
    UseCount,
    /// Newest first.
    Created,
}

/// `GET /v1/orgs/{org}/tokens` query.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TokenListQuery {
    /// `last_used` (default), `use_count` or `created`; each descending, ties
    /// broken by newest first.
    #[serde(default)]
    pub sort: Option<TokenSort>,
}

/// Order `tokens` by `sort`, descending; ties go newest first, then by id, so
/// the order is stable.
fn sort_api_tokens(tokens: &mut [scarab_identity::ApiToken], sort: TokenSort) {
    use std::cmp::Reverse;
    tokens.sort_by(|a, b| {
        let primary = match sort {
            // `Option` orders `None` first, so reversed it puts never-used last.
            TokenSort::LastUsed => Reverse(a.last_used_at).cmp(&Reverse(b.last_used_at)),
            TokenSort::UseCount => b.use_count.cmp(&a.use_count),
            TokenSort::Created => std::cmp::Ordering::Equal,
        };
        primary
            .then(b.created_at.cmp(&a.created_at))
            .then(a.id.cmp(&b.id))
    });
}

/// List every token issued within this org, org- and project-scoped alike,
/// whoever holds it. Administer on the Org. Records only — there is no
/// plaintext to return.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/tokens",
    params(("org" = String, Path, description = "org"), TokenListQuery),
    summary = "List the API tokens issued in an org",
    responses(
        (status = 200, body = [ApiTokenDto]),
        (status = 400, description = "unknown `sort`"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "API tokens not configured")
    )
)]
pub(crate) async fn list_api_tokens(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(q): Query<TokenListQuery>,
) -> Result<Json<Vec<ApiTokenDto>>, ApiError> {
    let store = st.api_tokens.as_ref().ok_or(ApiError::NotFound)?;
    let scope = scarab_identity::Scope::Org(org.clone());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    // This process's unwritten calls first, so the counts read here include
    // them.
    flush_api_token_uses(&st).await;
    let mut tokens = store
        .list(&org)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    sort_api_tokens(&mut tokens, q.sort.unwrap_or_default());
    let dtos: Vec<ApiTokenDto> = tokens.into_iter().map(ApiTokenDto::from).collect();
    Ok(Json(people::shown(st.identities.as_deref(), dtos).await))
}

/// The tokens the caller holds, in every org, newest first. A token caller
/// sees only the ones inside its own scope.
#[utoipa::path(
    get,
    path = "/v1/me/tokens",
    summary = "List your own API tokens",
    responses(
        (status = 200, body = [ApiTokenDto]),
        (status = 401, description = "not signed in"),
        (status = 404, description = "API tokens not configured")
    )
)]
pub(crate) async fn list_own_api_tokens(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ApiTokenDto>>, ApiError> {
    let store = st.api_tokens.as_ref().ok_or(ApiError::NotFound)?;
    let caller = authenticate(&st, &headers, Action::Read).await?;
    flush_api_token_uses(&st).await;
    let tokens = store
        .list_owned(&caller.principal.subject)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let dtos: Vec<ApiTokenDto> = tokens
        .into_iter()
        .filter(|t| caller_sees_own_token(&caller, t))
        .map(ApiTokenDto::from)
        .collect();
    Ok(Json(people::shown(st.identities.as_deref(), dtos).await))
}

/// May `caller` see and revoke `token` through `/v1/me/tokens`? Only its
/// owner, and when the caller is itself a token, only one inside that
/// token's scope: a token for one project must not list its owner's tokens
/// in other orgs.
fn caller_sees_own_token(caller: &Caller, token: &scarab_identity::ApiToken) -> bool {
    token.owner_subject == caller.principal.subject
        && caller
            .grant
            .as_ref()
            .is_none_or(|grant| grant.covers(&token.scope))
}

/// Revoke one of the caller's own tokens — permanent, and effective on the
/// very next request that presents it. A signed-in person only: a token is
/// refused.
#[utoipa::path(
    delete,
    path = "/v1/me/tokens/{id}",
    params(("id" = String, Path, description = "token id - NOT the token itself")),
    summary = "Revoke one of your own API tokens",
    responses(
        (status = 204, description = "revoked"),
        (status = 403, description = "the caller is an API token"),
        (status = 404, description = "no such live token of yours")
    )
)]
pub(crate) async fn revoke_own_api_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let store = st.api_tokens.as_ref().ok_or(ApiError::NotFound)?;
    let caller = authenticate(&st, &headers, Action::Write).await?;
    // A token may not revoke tokens here. This route checks ownership and
    // nothing else, so a leaked read-only token could otherwise revoke every
    // other token its owner holds, admin ones included. The org route asks
    // for Administer on the org; a token that may do that can use it.
    if caller.grant.is_some() {
        return Err(ApiError::Forbidden);
    }
    // Someone else's token answers exactly as a missing one does, so the
    // route says nothing about which ids exist.
    let token = store
        .by_id(&id)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .filter(|t| caller_sees_own_token(&caller, t))
        .ok_or(ApiError::NotFound)?;
    let now = st.clock.now().await.0;
    match store
        .revoke(&token.id, now)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
    {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(ApiError::NotFound),
    }
}

/// Revoke an issued token — permanent, and effective on the very next request
/// that presents it. Administer on the Org.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/tokens/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "token id - NOT the token itself")
    ),
    summary = "Revoke an issued API token",
    responses(
        (status = 204, description = "revoked"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such live token in this org")
    )
)]
pub(crate) async fn revoke_api_token(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let store = st.api_tokens.as_ref().ok_or(ApiError::NotFound)?;
    let scope = scarab_identity::Scope::Org(org.clone());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    // Scoped by org BEFORE revoking: `id` alone is a global handle, and an
    // admin of one org must not be able to reach into another's by guessing.
    let tokens = store
        .list(&org)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    if !tokens.iter().any(|t| t.id == id) {
        return Err(ApiError::NotFound);
    }
    let now = st.clock.now().await.0;
    match store
        .revoke(&id, now)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
    {
        true => Ok(StatusCode::NO_CONTENT),
        // Already revoked. Reported rather than smoothed over, so the stamp of
        // when the credential actually died is never quietly rewritten.
        false => Err(ApiError::NotFound),
    }
}
