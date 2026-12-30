//! Ending the login sessions of one person: all of somebody else's, by a global
//! administrator, or one's own except the one in use. Each session that ends
//! leaves a record in the log at `GET /v1/sign-ins` that says who ended it. API
//! tokens and connected apps keep working.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::{Extension, Json};
use serde::Serialize;
use utoipa::ToSchema;

use scarab_identity::{Action, EndSessions, IdentityStore, SessionStore};

use crate::auth::authenticate;
use crate::base::error::ApiError;
use crate::base::people::People;
use crate::state::AppState;
use crate::step_up::GuardCtx;

/// What ending sessions did.
#[derive(Debug, Serialize, ToSchema)]
pub struct SessionsEndedDto {
    /// How many sessions ended. One that had expired already does not count.
    pub ended: u64,
}

/// End every session of a person, the caller's own included when the person is
/// the caller. They can sign in again.
#[utoipa::path(
    delete,
    path = "/v1/principals/{id}/sessions",
    params(("id" = String, Path, description = "the person's id (a handle is accepted too)")),
    summary = "End every session of a person",
    responses(
        (status = 200, body = SessionsEndedDto),
        (status = 400, description = "a handle that names more than one person"),
        (status = 401, description = "not signed in"),
        (status = 403, description = "`step_up_required`; not a global administrator, or an API token"),
        (status = 404, description = "no such person, or this server has no sign-in"),
        (status = 503, description = "the people or the sessions could not be read or written; no session was ended")
    )
)]
pub(crate) async fn end_sessions_of_person(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path(who): Path<String>,
) -> Result<Json<SessionsEndedDto>, ApiError> {
    let sessions = st.sessions.as_deref().ok_or(ApiError::NotFound)?;
    let caller = authenticate(&st, &headers, Action::Administer).await?;
    if caller.grant.is_some() {
        return Err(ApiError::Denied(
            "an API token cannot end sessions, which belong to no org; use a signed-in session"
                .into(),
        ));
    }
    if !caller.may_globally(Action::Administer) {
        return Err(ApiError::Forbidden);
    }
    let identities = st.identities.as_deref();
    let id = match identities {
        Some(store) => scarab_identity::resolve_principal(store, &who)
            .await
            .map_err(|e| match e {
                scarab_identity::IdentityError::Issuance(_) => not_ended(e),
                ambiguous => ambiguous.into(),
            })?
            .ok_or_else(|| ApiError::NotFoundWith(format!("`{who}` is not a Scarab user")))?,
        None => who,
    };
    let handle = People::lookup(identities, [id.as_str()]).await.handle(&id);
    // With the id: `who` can be a handle, and the handle can name another
    // person by the time a request that waited is replayed. What was confirmed
    // is then no longer what is asked, and the replay is refused.
    guard
        .require_noting(vec![format!("sign out {handle} ({id}) everywhere")])
        .await?;
    let end = EndSessions {
        of: with_linked(identities, id).await?,
        keep: None,
        by: caller.principal.subject.clone(),
    };
    finish(&st, sessions, &end).await
}

/// End every session of the caller except the one this request came with. No
/// step-up: it takes access away and gives none.
#[utoipa::path(
    delete,
    path = "/v1/me/sessions/others",
    summary = "End your other sessions",
    responses(
        (status = 200, body = SessionsEndedDto),
        (status = 401, description = "not signed in"),
        (status = 403, description = "the caller is an API token"),
        (status = 404, description = "this server has no sign-in"),
        (status = 503, description = "the sessions could not be read or written; none was ended")
    )
)]
pub(crate) async fn end_my_other_sessions(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<SessionsEndedDto>, ApiError> {
    let sessions = st.sessions.as_deref().ok_or(ApiError::NotFound)?;
    let caller = authenticate(&st, &headers, Action::Write).await?;
    // Without a session of its own a caller has no other sessions, and nothing
    // to keep: a token would sign its owner out everywhere.
    let Some(current) = caller.session.as_ref().filter(|_| caller.grant.is_none()) else {
        return Err(ApiError::Denied(
            "an API token cannot end sessions; use a signed-in session".into(),
        ));
    };
    let identities = st.identities.as_deref();
    let subject = caller.principal.subject.clone();
    // The account this session signed in with may be linked into another's by
    // now. Their other sessions are those of the person, not of that account.
    let id = match identities {
        Some(store) => scarab_identity::resolve_principal(store, &subject)
            .await
            .map_err(not_ended)?
            .unwrap_or(subject),
        None => subject,
    };
    let end = EndSessions {
        of: with_linked(identities, id.clone()).await?,
        keep: Some(current.id_hash.clone()),
        by: id,
    };
    finish(&st, sessions, &end).await
}

/// `id`, and the accounts linked into it. Linking an account ends its sessions,
/// but a sign-in that ran at the same moment can store one that names the
/// account.
async fn with_linked(
    identities: Option<&dyn IdentityStore>,
    id: String,
) -> Result<Vec<String>, ApiError> {
    let linked = match identities {
        Some(store) => store.aliases_of(&id).await.map_err(not_ended)?,
        None => Vec::new(),
    };
    Ok(std::iter::once(id)
        .chain(linked.into_iter().map(|p| p.id))
        .collect())
}

async fn finish(
    st: &AppState,
    sessions: &dyn SessionStore,
    end: &EndSessions,
) -> Result<Json<SessionsEndedDto>, ApiError> {
    let now = st.clock.now().await.0;
    let ended = sessions.end_sessions(end, now).await.map_err(not_ended)?;
    Ok(Json(SessionsEndedDto { ended }))
}

/// A store that failed ended nothing: the sessions and their records are one
/// transaction.
fn not_ended(error: scarab_identity::IdentityError) -> ApiError {
    tracing::error!(%error, "could not end sessions");
    ApiError::Unavailable(
        "no session was ended: the database could not be read or written. Try again. An operator \
         finds the error in the server's log"
            .into(),
    )
}
