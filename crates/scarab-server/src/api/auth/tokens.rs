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
use scarab_identity::{Action, ApiToken, ChangeRecord, Principal, PrincipalTokenKind};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::roles::{holds_role_in, live_role_in, token_owner_roles};
use crate::auth::{authenticate, authorize_scoped, authorize_scoped_caller, Caller};
use crate::base::error::{ApiError, StrictJson, IDEMPOTENCY_KEY_REUSED};
use crate::base::orgs::note_org;
use crate::base::people;
use crate::base::write_headers::idempotency::{digest, sent_key};
use crate::state::flush_api_token_uses;
use crate::state::AppState;
use crate::step_up;
use crate::step_up::ops::{self, Op};

/// Who uses a new API token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenUser {
    /// The person who creates it, with the CLI or a script of their own.
    Me,
    /// An agent or a service, for that person. The token has the limits of an
    /// app: it approves no gate, gives no secret input, uploads no file and
    /// asks nobody to confirm anything.
    Agent,
}

impl From<TokenUser> for PrincipalTokenKind {
    fn from(user: TokenUser) -> Self {
        match user {
            TokenUser::Me => Self::Issued,
            TokenUser::Agent => Self::Agent,
        }
    }
}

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
    /// Who uses it: `me`, or `agent` for an agent or a service that acts for
    /// you. It cannot be changed later. A request without it is refused.
    pub used_by: TokenUser,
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
    /// Who uses it. See [`MintTokenRequest::used_by`].
    pub used_by: TokenUser,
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
    /// `true` when an earlier request with the same Idempotency key minted this
    /// token and it was never used: it has a new value, and the one before it
    /// no longer works. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaced: Option<bool>,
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
    /// `issued`: an API token its owner uses; `agent`: one they made for an
    /// agent or a service; `service`: a service account's.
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

/// The code of a repeated mint whose token was used, revoked or has expired.
const TOKEN_ALREADY_CREATED: &str = "token_already_created";

const MS_PER_DAY: i64 = 24 * 60 * 60 * 1000;

/// Mint a personal API token: owned by the caller, scoped to `org` (or one of
/// its projects). Kept for clients built before `POST /v1/me/tokens`; it does
/// exactly what that route does, with the org taken from the path.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/tokens",
    params(
        ("org" = String, Path, description = "org the token is scoped to"),
        ("Idempotency-Key" = Option<String>, Header, description = "1 to 128 visible ASCII characters that name this mint. The same request sent again with the same key leaves one token: if it was never used it gets a new value, and the one before it stops working. The key is yours, does not expire, and is shared by both mint routes")
    ),
    request_body = MintTokenRequest,
    summary = "Mint a personal API token in an org - the plaintext is returned ONCE",
    responses(
        (status = 200, body = MintedTokenDto, description = "a request sent earlier with this `Idempotency-Key` minted the token, and it was never used: `token` is its new value and `replaced` is true"),
        (status = 201, body = MintedTokenDto),
        (status = 400, description = "bad role, name, or lifetime, no `used_by`, or the role exceeds the minter's; or `Idempotency-Key` is not 1 to 128 visible ASCII characters or is sent twice"),
        (status = 403, description = "the caller holds no role in the target scope, or is itself a token"),
        (status = 404, description = "API tokens not configured"),
        (status = 409, description = "with an `Idempotency-Key`: JSON `{code, message}`. `idempotency_key_reused`: another request minted a token with this key. `token_already_created`: this request did, and the token was used, revoked or has expired since. `idempotency_key_in_progress`: the same request is being handled now; send it again after `Retry-After`. Nothing is minted")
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
    params(
        ("Idempotency-Key" = Option<String>, Header, description = "1 to 128 visible ASCII characters that name this mint. The same request sent again with the same key leaves one token: if it was never used it gets a new value, and the one before it stops working. The key is yours, does not expire, and is shared by both mint routes")
    ),
    request_body = MintOwnTokenRequest,
    summary = "Mint a personal API token - the plaintext is returned ONCE",
    responses(
        (status = 200, body = MintedTokenDto, description = "a request sent earlier with this `Idempotency-Key` minted the token, and it was never used: `token` is its new value and `replaced` is true"),
        (status = 201, body = MintedTokenDto),
        (status = 400, description = "bad role, name, or lifetime, no `used_by`, or the role exceeds the minter's; or `Idempotency-Key` is not 1 to 128 visible ASCII characters or is sent twice"),
        (status = 403, description = "the caller holds no role in the target scope, or is itself a token"),
        (status = 404, description = "API tokens not configured"),
        (status = 409, description = "with an `Idempotency-Key`: JSON `{code, message}`. `idempotency_key_reused`: another request minted a token with this key. `token_already_created`: this request did, and the token was used, revoked or has expired since. `idempotency_key_in_progress`: the same request is being handled now; send it again after `Retry-After`. Nothing is minted")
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
        used_by,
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
            used_by,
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

    let name = checked_token_name(&req.name)?;
    let lifetime = checked_expiry(&st, req.expires_in_days)?;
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

    let key = mint_key(
        headers,
        &caller,
        &TokenRequest {
            scope: &scope,
            name,
            role,
            expires_in_days: req.expires_in_days,
            kind: req.used_by.into(),
            operations: operations.as_deref(),
        },
    )?;
    let now = st.clock.now().await.0;
    if let Some(key) = &key {
        if let Some(used) = store.by_mint_key(&key.key).await? {
            return mint_again(st, store.as_ref(), &caller, key, used, now).await;
        }
    }

    let plaintext = new_token_value(scarab_identity::API_TOKEN_PREFIX);
    let token = scarab_identity::ApiToken {
        id: Uuid::new_v4().to_string(),
        name: name.to_string(),
        owner_subject: caller.principal.subject.clone(),
        scope,
        role,
        expires_at: now + lifetime,
        created_by: caller.principal.subject.clone(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: req.used_by.into(),
        operations,
        audience: None,
        oauth_client: None,
    };
    note_org(st.connections.as_deref(), token.scope.org()).await?;
    let hash = token.stored_hash(&plaintext);
    match &key {
        None => store.put(&token, &hash).await?,
        // Another request with the key was first. Its client may be reading
        // the value now, so this one does not replace it.
        Some(key) if !store.put_keyed(&token, &hash, key).await? => {
            return Err(ApiError::IdempotencyKeyInProgress)
        }
        Some(_) => {}
    }
    Ok(minted(st, StatusCode::CREATED, plaintext, token, None).await)
}

/// What a mint asked for, once checked.
struct TokenRequest<'a> {
    scope: &'a scarab_identity::Scope,
    name: &'a str,
    role: scarab_identity::Role,
    expires_in_days: u32,
    kind: PrincipalTokenKind,
    operations: Option<&'a [String]>,
}

/// The Idempotency key of `headers` as the store keeps it, or `None` when the
/// request has none. It belongs to the person, and both mint routes share it.
/// The request's digest covers the key too, so it does not show that two
/// people asked for the same token.
fn mint_key(
    headers: &HeaderMap,
    caller: &Caller,
    request: &TokenRequest<'_>,
) -> Result<Option<scarab_identity::MintKey>, ApiError> {
    let Some(key) = sent_key(headers)? else {
        return Ok(None);
    };
    let key = json!({ "principal": caller.principal.subject, "key": key });
    let project = match request.scope {
        scarab_identity::Scope::Org(_) => None,
        scarab_identity::Scope::Project { name, .. } => Some(scarab_forge::project_name_key(name)),
    };
    // What the request leaves out is left out here, so a field a later server
    // adds changes no digest of a request that does not send it.
    let mut asked = json!({
        "org": request.scope.org(),
        "name": request.name,
        "role": request.role.as_str(),
        "expires_in_days": request.expires_in_days,
    });
    if let Some(project) = project {
        asked["project"] = project.into();
    }
    if !request.kind.used_by_its_owner() {
        asked["used_by"] = request.kind.as_str().into();
    }
    if let Some(operations) = request.operations {
        asked["operations"] = operations.into();
    }
    Ok(Some(scarab_identity::MintKey {
        key: digest(&json!(["scarab token mint key v1", key])),
        request: digest(&json!(["scarab token mint request v1", key, asked])),
    }))
}

/// Answer a request whose Idempotency key is `used`. The token's value was in one
/// answer and is stored nowhere, so it cannot be given again: a token never
/// used gets a new value, and any other is refused, because its value reached
/// someone or somebody ended it.
///
/// Two requests at once cannot both replace the value: the second one's
/// `held.stored_hash` is out of date by then. So a slow request never takes
/// away a value a later one has already been given.
async fn mint_again(
    st: &AppState,
    store: &dyn scarab_identity::ApiTokenStore,
    caller: &Caller,
    key: &scarab_identity::MintKey,
    used: scarab_identity::UsedMintKey,
    now: i64,
) -> Result<Response, ApiError> {
    let same_request = used.request == key.request;
    let conflict = |code: &'static str, message: String| ApiError::Coded {
        status: StatusCode::CONFLICT,
        code,
        message,
    };
    // The retention sweep deletes a token a while after it ended, and leaves
    // the key: a late retry must not mint a second one.
    let Some(held) = used.token else {
        return Err(if same_request {
            conflict(
                TOKEN_ALREADY_CREATED,
                "this Idempotency key already created a token, which has ended and was deleted \
                 since. To create another token, use a new key"
                    .into(),
            )
        } else {
            conflict(
                IDEMPOTENCY_KEY_REUSED,
                "this Idempotency key created a token with another request, so nothing was \
                 created; use a new key to create another token"
                    .into(),
            )
        });
    };
    let name = &held.token.name;
    // The key's digest names the person already; a token is handed to nobody
    // else, whatever that digest becomes.
    if !same_request || held.token.owner_subject != caller.principal.subject {
        return Err(conflict(
            IDEMPOTENCY_KEY_REUSED,
            format!(
                "this Idempotency key created token `{name}` with another request, so nothing \
                 was created; use a new key to create another token"
            ),
        ));
    }
    let ended = if held.token.revoked_at.is_some() {
        Some("was revoked since. To create another token, use a new key".to_string())
    } else if !held.token.is_live(now) {
        Some("has expired since. To create another token, use a new key".to_string())
    } else if held.token.last_used_at.is_some() {
        Some(format!(
            "has been used since, so it was not replaced. Scarab keeps no copy of a token's \
             value: if you do not have it, revoke `{name}` and create another token with a new key"
        ))
    } else {
        None
    };
    if let Some(ended) = ended {
        return Err(conflict(
            TOKEN_ALREADY_CREATED,
            format!("this Idempotency key already created token `{name}`, which {ended}"),
        ));
    }
    let plaintext = new_token_value(scarab_identity::API_TOKEN_PREFIX);
    let hash = held.token.stored_hash(&plaintext);
    if !store
        .replace_unused_value(&held.token.id, &held.stored_hash, &hash)
        .await?
    {
        return Err(ApiError::IdempotencyKeyInProgress);
    }
    Ok(minted(st, StatusCode::OK, plaintext, held.token, Some(true)).await)
}

/// The answer that carries a token's value, the one place it is shown.
pub(super) async fn minted(
    st: &AppState,
    status: StatusCode,
    plaintext: String,
    token: scarab_identity::ApiToken,
    replaced: Option<bool>,
) -> Response {
    let answer = MintedTokenDto {
        token: plaintext,
        record: ApiTokenDto::from(token),
        replaced,
    };
    let shown = people::shown(st.identities.as_deref(), answer).await;
    (status, Json(shown)).into_response()
}

/// The name a mint asked for, or 400 when it has none.
pub(super) fn checked_token_name(name: &str) -> Result<&str, ApiError> {
    match name.trim() {
        "" => Err(ApiError::BadRequest(
            "token `name` must not be empty".into(),
        )),
        name => Ok(name),
    }
}

/// How long a token of `days` lives, in ms, or 400: every token expires, and
/// within the operator's limit.
pub(super) fn checked_expiry(st: &AppState, days: u32) -> Result<i64, ApiError> {
    let most = st.credential_limits.token_days;
    if days == 0 || days > most {
        return Err(ApiError::BadRequest(format!(
            "`expires_in_days` must be from 1 to {most}, the longest a token may last on this \
             server"
        )));
    }
    Ok(i64::from(days) * MS_PER_DAY)
}

/// A new token's value, `prefix` and 32 random bytes. The random half of minting lives HERE, at the
/// composition root: a CSPRNG is I/O, so `scarab-identity` — which owns the
/// hash and the authority math — cannot mint a token it is able to verify
/// (ADR-0031).
pub(super) fn new_token_value(prefix: &str) -> String {
    format!("{prefix}{}", random_token_secret())
}

/// The operation list a mint asked for, checked (ADR-0086 §6): `None` stays
/// `None` (no list). A list must name at least one operation, each an
/// ApiOperation of the route table that an API token can perform; it is
/// stored sorted, each id once.
pub(super) fn token_operation_list(
    requested: Option<Vec<String>>,
) -> Result<Option<Vec<String>>, ApiError> {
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
    let mut tokens = store.list(&org).await.map_err(ApiError::from)?;
    sort_api_tokens(&mut tokens, q.sort.unwrap_or_default());
    let dtos: Vec<ApiTokenDto> = tokens.into_iter().map(ApiTokenDto::from).collect();
    Ok(Json(people::shown(st.identities.as_deref(), dtos).await))
}

/// The tokens the caller holds, in every org, newest first. A token caller
/// sees only the ones inside its own scope, and a service account's token
/// only itself.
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
        .map_err(ApiError::from)?;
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
/// in other orgs. A service account's token sees itself alone: what else its
/// service account holds is for the org's admins.
fn caller_sees_own_token(caller: &Caller, token: &scarab_identity::ApiToken) -> bool {
    let inside = |grant: &scarab_identity::ApiToken| match caller.service_account_roles {
        Some(_) => grant.id == token.id,
        None => grant.covers(&token.scope),
    };
    token.owner_subject == caller.principal.subject && caller.grant.as_ref().is_none_or(inside)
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
        .map_err(ApiError::from)?
        .filter(|t| caller_sees_own_token(&caller, t))
        .ok_or(ApiError::NotFound)?;
    let now = st.clock.now().await.0;
    // In the caller's own log, and in the org's while they hold a role there.
    let org = token.scope.org();
    let org = holds_role_in(&st, &caller.principal, org)
        .await
        .then(|| org.to_string());
    let record = revoke_record(
        &caller,
        &ops::TOKEN_REVOKE_OWN,
        org,
        &[&token.id],
        &token,
        now,
    );
    match store
        .revoke(&token.id, now, Some(&record))
        .await
        .map_err(ApiError::from)?
    {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(ApiError::NotFound),
    }
}

/// The record of `caller`'s revoke of `token`, under operation `op`. The
/// revoke works when the log cannot take it.
fn revoke_record(
    caller: &Caller,
    op: &Op,
    org: Option<String>,
    target: &[&str],
    token: &ApiToken,
    now: i64,
) -> ChangeRecord {
    let mut event = step_up::change_event(caller, op, org, target, None, now);
    event.detail = serde_json::json!({ "name": token.name });
    ChangeRecord::best_effort(event)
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
    let caller = authorize_scoped_caller(&st, &headers, Action::Administer, Some(&scope)).await?;
    // Scoped by org BEFORE revoking: `id` alone is a global handle, and an
    // admin of one org must not be able to reach into another's by guessing.
    let tokens = store.list(&org).await.map_err(ApiError::from)?;
    let token = tokens
        .iter()
        .find(|t| t.id == id)
        .ok_or(ApiError::NotFound)?;
    let now = st.clock.now().await.0;
    let record = revoke_record(
        &caller,
        &ops::TOKEN_REVOKE,
        Some(org.clone()),
        &[&org, &id],
        token,
        now,
    );
    match store
        .revoke(&id, now, Some(&record))
        .await
        .map_err(ApiError::from)?
    {
        true => Ok(StatusCode::NO_CONTENT),
        // Already revoked. Reported rather than smoothed over, so the stamp of
        // when the credential actually died is never quietly rewritten.
        false => Err(ApiError::NotFound),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_identity::{Role, Scope};

    /// The digests a server stored must be the ones a later server computes, or
    /// a mint sent again after an upgrade leaves a second token or is refused
    /// as another request. The values were computed outside this code: if this
    /// fails, fix what changed the form, not the values.
    #[test]
    fn a_mint_keeps_its_v1_digests() {
        let caller = Caller {
            principal: Principal {
                subject: "wes".into(),
                handle: "wes".into(),
                display_name: None,
                roles: vec![],
            },
            grant: None,
            via: None,
            session: None,
            plugin_installation: None,
            service_account_roles: None,
        };
        let mut headers = HeaderMap::new();
        headers.insert("idempotency-key", "deploy-bot-1".parse().unwrap());
        let operations = ["repo.dispatch".to_string(), "run.read".to_string()];
        let project = Scope::Project {
            org: "Acme".into(),
            name: "Web".into(),
        };
        for (scope, operations, request) in [
            (
                Scope::Org("Acme".into()),
                None,
                "da51a67ceac2382e3dde296c06596f535fb1c769edb901558d0a2c411ffcd092",
            ),
            (
                project,
                Some(&operations[..]),
                "97926d30f28e394c709eb27d037d2c258ec16c134bded321800cd2f172e90571",
            ),
        ] {
            let asked = TokenRequest {
                scope: &scope,
                name: "ci",
                role: Role::Viewer,
                expires_in_days: 30,
                kind: PrincipalTokenKind::Issued,
                operations,
            };
            let held = mint_key(&headers, &caller, &asked).ok().flatten();
            let held = held.expect("the request has a key");
            assert_eq!(
                [held.key.as_str(), held.request.as_str()],
                [
                    "11810b5d7c6a579bec1fc643fda17a3185602ad2f758bbeb1a10a4c87f044b50",
                    request,
                ]
            );
        }
    }
}
