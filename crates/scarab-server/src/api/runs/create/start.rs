//! Starting a Run once: the `Idempotency-Key` of a request that starts one,
//! the two digests the Run keeps of it, and the answer to a request whose
//! key a Run already holds.
//!
//! A client that loses the answer to a start sends the same request again
//! with the same key, and is told of the Run the first one started. The key
//! itself is never stored, logged or named in an answer.

use std::future::Future;

use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use scarab_engine::{Db, DbError, RunId, RunStartKey, RunStatus};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use crate::auth::Caller;
use crate::base::error::{ApiError, IDEMPOTENCY_UNAVAILABLE};
use crate::base::run_facts::run_status_name;
use crate::state::AppState;

const HEADER: &str = "Idempotency-Key";
/// The most characters of a key.
const KEY_MAX: usize = 128;

/// The answer to a request that starts a Run: the Run it started, or the one
/// an earlier request with the same Idempotency key started.
#[derive(Debug, Serialize, ToSchema)]
pub struct CreateRunResponse {
    pub id: String,
    /// The Run's status now. Absent only when an earlier request started the
    /// Run and the caller's token or Plugin may not read Runs (`run.read`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// When an earlier request started the Run, in unix milliseconds. Absent
    /// for a Run this request started, and where `status` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    /// `true` when an earlier request with the same Idempotency key started
    /// this Run and this request started nothing. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub already_started: Option<bool>,
}

/// What a handler that starts a Run answers with.
pub(crate) type StartAnswer = Result<(StatusCode, Json<CreateRunResponse>), ApiError>;

/// What a key is scoped to besides its caller: the same key names another
/// Run on another route and in another Project.
pub(crate) struct KeyScope<'a> {
    /// Hashed, so a route's text here never changes, whatever its path does.
    pub(crate) route: &'static str,
    /// The org and Project; `None` for an inline Run, which has none.
    pub(crate) project: Option<(&'a str, &'a str)>,
}

/// The Idempotency key of `headers` as the Run keeps it, or `None` when the
/// request has none.
///
/// It belongs to the caller: the person, and the OAuth app or the Plugin
/// installation acting for them, so an app cannot ask about the keys the
/// person's own client used. A person's browser, CLI and personal API tokens
/// are one caller, and so is an app before and after it refreshes its token.
///
/// `request` gives what the request asks for, with every field at its default
/// left out: a field a later server adds then changes no digest of a request
/// that does not send it. It is not called for a request with no key.
///
/// # Errors
/// 400 for a key that is not 1 to 128 visible ASCII characters, or sent twice.
pub(crate) fn start_key(
    headers: &HeaderMap,
    caller: &Caller,
    scope: KeyScope<'_>,
    request: impl FnOnce() -> Value,
) -> Result<Option<RunStartKey>, ApiError> {
    let mut sent = headers.get_all(HEADER).iter();
    let Some(key) = sent.next() else {
        return Ok(None);
    };
    if sent.next().is_some() {
        return Err(ApiError::BadRequest(format!("`{HEADER}` is sent twice")));
    }
    let key = key
        .to_str()
        .ok()
        .filter(|k| (1..=KEY_MAX).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| {
            ApiError::BadRequest(format!(
                "`{HEADER}` must be 1 to {KEY_MAX} visible ASCII characters, with no space"
            ))
        })?;
    // The Project's name is compared as a role on it is: ASCII case folded.
    // It is not the repository's id on the forge, which a renamed repository
    // keeps: a binding has none until the forge was read
    // (`ResolvedRepo::forge_repo_id`), and a key whose digest changes when
    // the id arrives would start a second Run.
    let project = scope
        .project
        .map(|(org, name)| [org.to_string(), scarab_forge::project_name_key(name)]);
    Ok(Some(digests(
        json!({
            "route": scope.route,
            "principal": caller.principal.subject,
            "oauth_client": caller.grant.as_ref().and_then(|t| t.oauth_client.as_ref()),
            "plugin_installation": caller.plugin_installation,
            "project": project,
            "key": key,
        }),
        &request(),
    )))
}

/// The two digests of a key. The request's covers the key as well: a request
/// may hold a password that is easy to guess, and its digest alone would let
/// a reader of the database check a guess.
fn digests(key: Value, request: &Value) -> RunStartKey {
    RunStartKey {
        key: digest(&json!(["scarab run start key v1", key])),
        request: digest(&json!(["scarab run start request v1", key, request])),
    }
}

/// SHA-256 in hex of `value` as JSON with every object's keys sorted. Two
/// values have one text only when they are equal.
fn digest(value: &Value) -> String {
    let mut text = String::new();
    write_sorted(value, &mut text);
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn write_sorted(value: &Value, out: &mut String) {
    match value {
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_by_key(|(name, _)| *name);
            out.push('{');
            for (i, (name, field)) in fields.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::from(name.as_str()).to_string());
                out.push(':');
                write_sorted(field, out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_sorted(item, out);
            }
            out.push(']');
        }
        plain => out.push_str(&plain.to_string()),
    }
}

/// Start a Run with `start`, unless a Run holds `key`: then answer with that
/// Run and never poll `start`. `start` claims the key as it writes the Run.
///
/// With a key, `start` runs to its end when the client goes away
/// ([`RequestTasks`](crate::state::RequestTasks)): its Run holds the key from
/// its first row on, and the client that sends the request again is told of
/// it.
///
/// An error of a keyed `start` is not answered before the key is looked up
/// again: the same request sent twice at once may lose to the other one
/// anywhere, at an Upload the other claimed or at a per-person limit it took,
/// and both are the same start. A lookup that fails is the answer then, a 500
/// that leaves open whether a Run is started, where the refusal would say
/// that none is.
pub(crate) async fn start_once(
    st: &AppState,
    caller: &Caller,
    key: Option<&RunStartKey>,
    start: impl Future<Output = Result<RunId, ApiError>> + Send + 'static,
) -> StartAnswer {
    let Some(key) = key else {
        return start.await.map(started);
    };
    let db = st.db.as_ref();
    if let Some(answer) = held_answer(db, caller, key).await? {
        return answer;
    }
    let refused = match st
        .request_tasks
        .finish("the start of the run", start)
        .await?
    {
        Ok(run) => return Ok(started(run)),
        // No index, so no Run was started, and a lookup reads every Run.
        Err(
            unavailable @ ApiError::Coded {
                code: IDEMPOTENCY_UNAVAILABLE,
                ..
            },
        ) => return Err(unavailable),
        Err(refused) => refused,
    };
    match held_answer(db, caller, key).await? {
        Some(answer) => answer,
        None => Err(refused),
    }
}

/// The answer to the request that started `run`.
fn started(run: RunId) -> (StatusCode, Json<CreateRunResponse>) {
    (
        StatusCode::CREATED,
        Json(CreateRunResponse {
            id: run.0,
            status: Some(run_status_name(RunStatus::Pending).to_string()),
            created_at: None,
            already_started: None,
        }),
    )
}

/// The answer to a request whose key a Run holds; `None` when none does. The
/// caller was authorized to start this Run, so it is told the Run's id; more
/// of the Run needs `run.read`.
async fn held_answer(
    db: &dyn Db,
    caller: &Caller,
    key: &RunStartKey,
) -> Result<Option<StartAnswer>, DbError> {
    let Some(holder) = db.start_key_holder(&key.key).await? else {
        return Ok(None);
    };
    if holder.request != key.request {
        return Ok(Some(Err(ApiError::IdempotencyKeyReused(holder.run))));
    }
    if holder.creating {
        return Ok(Some(Err(ApiError::IdempotencyKeyInProgress)));
    }
    let may_read = caller.admits_operation("run.read");
    Ok(Some(Ok((
        StatusCode::OK,
        Json(CreateRunResponse {
            id: holder.run.0,
            status: may_read.then(|| run_status_name(holder.status).to_string()),
            created_at: may_read.then_some(holder.created_at.0),
            already_started: Some(true),
        }),
    ))))
}
