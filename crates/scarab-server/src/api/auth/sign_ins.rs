//! `GET /v1/sign-ins`: the log of sign-ins and sign-outs, for a global
//! administrator. A sign-in belongs to no Org, so nobody else reads one.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_identity::{Action, SignInFilter, SignInKind};

use crate::auth::authenticate;
use crate::base::error::ApiError;
use crate::base::people::{People, PersonDto};
use crate::state::AppState;

const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 200;

/// `?person&kind&before&limit`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignInsQuery {
    #[serde(default)]
    pub person: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub before: Option<i64>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// One row of the log.
#[derive(Debug, Serialize, ToSchema)]
pub struct SignInDto {
    /// Pass the last one as `before` for the next page.
    pub seq: i64,
    /// Unix ms. Of the last one, in a row that counts several.
    pub at: i64,
    /// `signed_in`, `signed_out`, `refused`, or `ended`: somebody else ended the
    /// session, or the person did from another one.
    pub kind: String,
    /// Absent when refused: nobody is known then.
    pub person: Option<PersonDto>,
    /// The login provider's id. Absent when a session ends: its sign-in has
    /// it, under the same `session_hash`.
    pub provider: Option<String>,
    /// `browser`, or `api` (`POST /v1/auth/login`).
    pub login_kind: Option<String>,
    /// Why it was refused: `provider_denied`, `no_login_started`,
    /// `state_mismatch`, `link_only_provider`, `code_refused`,
    /// `access_removed` or `provider_failed`.
    pub reason: Option<String>,
    /// How many sign-ins the row stands for: more than 1 when refusals were
    /// counted together.
    pub count: i32,
    /// SHA-256 of the session id, as in the security event log.
    pub session_hash: Option<String>,
    /// Who ended the session; only in an `ended` record.
    pub ended_by: Option<PersonDto>,
    /// The address the sign-in came from, in a `signed_in` record or one
    /// `refused` sign-in. Absent unless the operator turned it on
    /// (`scarab.audit.clientAddress`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_address: Option<String>,
}

/// A page of the log, newest first.
#[derive(Debug, Serialize, ToSchema)]
pub struct SignInsResponse {
    pub sign_ins: Vec<SignInDto>,
    /// Pass as `before` for the next page; absent on the last.
    pub next_before: Option<i64>,
}

/// Sign-ins, sign-outs and refused sign-ins.
#[utoipa::path(
    get,
    path = "/v1/sign-ins",
    params(
        ("person" = Option<String>, Query, description = "only this person's, by handle or id; accounts linked into theirs count"),
        ("kind" = Option<String>, Query, description = "`signed_in`, `signed_out`, `refused` or `ended`"),
        ("before" = Option<i64>, Query, description = "only rows with seq below this (paging)"),
        ("limit" = Option<u32>, Query, description = "page size (default 50, max 200)")
    ),
    summary = "Sign-ins and sign-outs across the install",
    responses(
        (status = 200, body = SignInsResponse),
        (status = 400, description = "an unknown kind or parameter"),
        (status = 401, description = "not signed in"),
        (status = 403, description = "not a global administrator, or an API token")
    )
)]
pub(crate) async fn sign_ins(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<SignInsQuery>,
) -> Result<Json<SignInsResponse>, ApiError> {
    let caller = authenticate(&st, &headers, Action::Read).await?;
    if caller.grant.is_some() {
        return Err(ApiError::Denied(
            "an API token cannot read sign-ins, which belong to no org; use a signed-in session"
                .into(),
        ));
    }
    if !caller.may_globally(Action::Administer) {
        return Err(ApiError::Forbidden);
    }
    let kind = match q.kind.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => Some(SignInKind::parse(k).ok_or_else(|| {
            ApiError::BadRequest("`kind` is signed_in, signed_out, refused or ended".into())
        })?),
        None => None,
    };
    let identities = st.identities.as_deref();
    let principals = match q.person.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(who) => {
            let id = People::lookup(identities, [who]).await.id(who);
            // A record holds an id, never a handle.
            let linked = match identities {
                Some(store) => store
                    .aliases_of(&id)
                    .await
                    .map_err(|e| ApiError::Internal(e.to_string()))?,
                None => Vec::new(),
            };
            std::iter::once(id)
                .chain(linked.into_iter().map(|p| p.id))
                .collect()
        }
        None => Vec::new(),
    };
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let mut rows = match &st.sign_ins {
        // One more than the page says whether there is a next one.
        Some(sign_ins) => sign_ins
            .log()
            .list_sign_ins(&SignInFilter {
                principals,
                kind,
                before_seq: q.before,
                limit: limit + 1,
            })
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?,
        None => Vec::new(),
    };
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let named: Vec<&str> = rows
        .iter()
        .flat_map(|r| r.principal_id.iter().chain(&r.ended_by))
        .map(String::as_str)
        .collect();
    let people = People::lookup(identities, named).await;
    Ok(Json(SignInsResponse {
        next_before: rows.last().filter(|_| more).map(|r| r.seq),
        sign_ins: rows
            .into_iter()
            .map(|r| SignInDto {
                seq: r.seq,
                at: r.at,
                kind: r.kind,
                person: r.principal_id.as_deref().map(|id| people.person(id)),
                provider: r.provider,
                login_kind: r.login_kind,
                reason: r.reason,
                count: r.count,
                session_hash: r.session_hash,
                ended_by: r.ended_by.as_deref().map(|id| people.person(id)),
                client_address: r.client_address,
            })
            .collect(),
    }))
}
