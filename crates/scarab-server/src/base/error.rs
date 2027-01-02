//! The error every handler answers with, and the HTTP response each kind of
//! it is.
//!
//! The kinds whose body is a type of a higher layer (a step-up refusal, a
//! compile error) carry that body already serialized, by the layer that owns
//! the type.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use scarab_engine::{DbError, RunId};
use serde::Serialize;
use utoipa::ToSchema;

/// The seconds a client waits before it asks again for a file slot
/// ([`ApiError::SlotBusy`]): long enough for a small file to finish.
pub const SLOT_RETRY_AFTER_SECS: u64 = 2;

/// The seconds a client waits before it sends a start again while another
/// request with its Idempotency key is creating the Run or the token
/// ([`ApiError::IdempotencyKeyInProgress`]): a creation is a few writes.
const START_RETRY_AFTER_SECS: u64 = 2;

/// The code of a keyed start refused because nothing keeps its key to one
/// Run now ([`DbError::StartKeysUnenforced`]).
pub(crate) const IDEMPOTENCY_UNAVAILABLE: &str = "idempotency_unavailable";

/// The code of a request whose Idempotency key belongs to another request.
pub(crate) const IDEMPOTENCY_KEY_REUSED: &str = "idempotency_key_reused";

/// What a reader is told when a log cannot be read. The store's own error
/// can name its address and bucket, so it is in the server's log only.
pub(crate) const LOG_READ_FAILED: &str =
    "log storage read failed: an operator finds the error in the server's log";

/// The JSON body of a refusal a client acts on by its `code`. Some have more
/// fields beside these two. A refusal without a code is plain text.
#[derive(Serialize, ToSchema)]
pub struct CodedError {
    pub code: &'static str,
    /// What to tell a person.
    pub message: String,
}

pub enum ApiError {
    NotFound,
    /// A 404 whose text tells the caller what to change (e.g. the valid
    /// attempt ids).
    NotFoundWith(String),
    Unauthorized,
    Forbidden,
    BadRequest(String),
    /// The request conflicts with the resource's current state (e.g. rerunning a
    /// step whose dependency has not succeeded, or retrying a non-failed step).
    Conflict(String),
    /// The request is well-formed but the capability does not exist here — e.g. a
    /// forge adapter that cannot enumerate its repos (ADR-0060). Distinct from
    /// `NotFound` (wrong resource) and `BadRequest` (wrong request).
    NotImplemented(String),
    /// Refused for a reason the caller should read — not a missing role
    /// (that is [`ApiError::Forbidden`]) but a policy: a third-party plugin,
    /// a killed installation (ADR-0072).
    Denied(String),
    /// The resource used to exist here and was retired on purpose; the text
    /// says where it went (410). The per-repo environment writes, replaced by
    /// the org-level Environment (ADR-0071).
    Gone(String),
    /// A conditional request's `If-Match` / `If-None-Match` did not hold
    /// (412); the text says why.
    PreconditionFailed(String),
    Db(DbError),
    /// `403 step_up_required` (ADR-0073 §5): a crown-jewel operation without
    /// a valid StepUpConfirmation. JSON body: a
    /// [`StepUpRefusal`](crate::step_up::StepUpRefusal), built by its
    /// `into_api_error`.
    StepUpRequired(JsonBody),
    /// `403 fresh_login_required` (ADR-0073 §2): a FIRST passkey can be
    /// enrolled only from a browser login made in the last 5 minutes.
    /// `login_url` is that login, naming the caller's provider
    /// (`AppState::fresh_login`). `None` for a caller holding only
    /// link-only accounts: no login signs in as them, and `link_first`
    /// says what to do instead; the body then has no `login_url`.
    FreshLoginRequired {
        login_url: Option<String>,
        link_first: Option<String>,
    },
    /// A refusal the client acts on by its `code`: a passkey / step-up
    /// ceremony check, a dispatch whose ref moved since the form was read.
    /// JSON body: a [`CodedError`].
    Coded {
        status: StatusCode,
        code: &'static str,
        message: String,
    },
    /// Another request with this Idempotency key is being handled now: it is
    /// creating its Run, which may still fail and give the key back, or it
    /// minted or replaced its API token at the same moment (409). The answer
    /// names neither and says when to ask again. JSON body `{code, message}` and
    /// `Retry-After`.
    IdempotencyKeyInProgress,
    /// This Run holds the Idempotency key, and another request started it
    /// (409). JSON body `{code, message, run}`.
    IdempotencyKeyReused(RunId),
    /// Too many of something pending (429) — a requester's live
    /// StepUpConfirmationRequests (ADR-0073 §6). The text says what.
    TooManyRequests(String),
    /// The person had this server ask a forge too often (429): they may ask
    /// again after `Retry-After`. The text says what they asked for.
    AskedTooOften {
        retry_after_secs: u64,
        message: String,
    },
    /// This server holds as many files in memory as it allows, for the
    /// person (429) or for the replica (503): an upload, a download or a
    /// dispatch's files. It clears as the others finish, so the answer
    /// carries `Retry-After` ([`SLOT_RETRY_AFTER_SECS`]); a refusal that
    /// waiting does not clear never does.
    SlotBusy {
        status: StatusCode,
        message: String,
    },
    /// A dependency that must work for the request to be safe is down (503):
    /// a crown jewel whose authorisation cannot be recorded does not run.
    Unavailable(String),
    /// A Pipeline that does not compile (400), with each error's fields.
    /// JSON body: a
    /// [`CompileErrorResponse`](crate::launch::admission::CompileErrorResponse),
    /// built by its `into_api_error`.
    Compile(JsonBody),
    /// A log body read failed while the index says chunks exist — the bytes are
    /// gone or unreachable, and the reader must be told rather than handed a
    /// plausible blank pane (ADR-0063 part 5: absence is authoritative only when
    /// the index records no chunks). The text is the
    /// [`LogError`](crate::logs::LogError)'s.
    LogRead(String),
    /// The server failed in a way that is neither the database nor the log
    /// store (500), e.g. a webhook delivery's task stopped. The text says what.
    Internal(String),
    /// A forge this request depends on could not be read (502): a webhook
    /// delivery whose Pipeline files could not be read and that created
    /// nothing. The text says what to do.
    BadGateway(String),
}

impl From<DbError> for ApiError {
    fn from(e: DbError) -> Self {
        match e {
            // Coded, so a client can tell it from a gateway's 503, after
            // which a run may have started. No `Retry-After`: it lasts until
            // the server is restarted.
            DbError::StartKeysUnenforced => ApiError::Coded {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: IDEMPOTENCY_UNAVAILABLE,
                message: "no run was started: this server cannot keep an Idempotency key to one \
                          run now, because an index of its database (`runs_start_key_idx`) is \
                          missing or not finished. The server builds it when it starts; send \
                          the request again after that"
                    .into(),
            },
            DbError::RunFilesBeingDeleted => ApiError::Coded {
                status: StatusCode::CONFLICT,
                code: "files_being_deleted",
                message: "an admin is deleting files of this run, and it cannot be rerun, retried \
                          or pinned until that is finished; GET /v1/runs/{id}/file-deletions \
                          shows how far it is"
                    .into(),
            },
            e => ApiError::Db(e),
        }
    }
}

/// A failed store is a 500 whose text is in the log; the registry's own
/// refusals are the caller's to read.
impl From<scarab_forge::RegistryError> for ApiError {
    fn from(e: scarab_forge::RegistryError) -> Self {
        match e {
            scarab_forge::RegistryError::Store(_) => ApiError::Db(DbError::Other(e.to_string())),
            refused => ApiError::BadRequest(refused.to_string()),
        }
    }
}

/// As for the registry: `Issuance` is the variant the identity stores report
/// their database's errors with.
impl From<scarab_identity::IdentityError> for ApiError {
    fn from(e: scarab_identity::IdentityError) -> Self {
        match e {
            scarab_identity::IdentityError::Issuance(_) => {
                ApiError::Db(DbError::Other(e.to_string()))
            }
            // The store saw a removal that came after the handler looked.
            scarab_identity::IdentityError::AccessRemoved => ApiError::Conflict(
                "the access of the person this names was removed from this Scarab; an owner can \
                 restore it"
                    .into(),
            ),
            scarab_identity::IdentityError::Busy => ApiError::Unavailable(e.to_string()),
            refused => ApiError::BadRequest(refused.to_string()),
        }
    }
}

impl From<scarab_project::ProjectError> for ApiError {
    fn from(e: scarab_project::ProjectError) -> Self {
        ApiError::Db(DbError::Other(e.to_string()))
    }
}

/// A JSON response body, serialized where its type lives so this layer need
/// not name the type. Its bytes are the ones `Json(value)` sends.
pub struct JsonBody(String);

impl JsonBody {
    /// `value` as JSON. A value that does not serialize answers 500, as
    /// `Json` does.
    pub fn of<T: Serialize>(value: &T) -> Result<Self, ApiError> {
        serde_json::to_string(value)
            .map(Self)
            .map_err(|e| ApiError::Internal(e.to_string()))
    }
}

impl IntoResponse for JsonBody {
    fn into_response(self) -> Response {
        (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            self.0,
        )
            .into_response()
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            ApiError::NotFound => (StatusCode::NOT_FOUND, "not found").into_response(),
            ApiError::NotFoundWith(m) => (StatusCode::NOT_FOUND, m).into_response(),
            ApiError::Unauthorized => {
                (StatusCode::UNAUTHORIZED, "authentication required").into_response()
            }
            ApiError::Forbidden => (StatusCode::FORBIDDEN, "insufficient role").into_response(),
            ApiError::Denied(m) => (StatusCode::FORBIDDEN, m).into_response(),
            ApiError::Gone(m) => (StatusCode::GONE, m).into_response(),
            ApiError::PreconditionFailed(m) => (StatusCode::PRECONDITION_FAILED, m).into_response(),
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, m).into_response(),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, m).into_response(),
            ApiError::NotImplemented(m) => (StatusCode::NOT_IMPLEMENTED, m).into_response(),
            ApiError::Db(e) => {
                tracing::error!(error = %e, "a request failed on the database");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "db error: an operator finds it in the server's log",
                )
                    .into_response()
            }
            ApiError::LogRead(e) => {
                tracing::error!(error = %e, "a request failed on log storage");
                (StatusCode::INTERNAL_SERVER_ERROR, LOG_READ_FAILED).into_response()
            }
            ApiError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
            ApiError::BadGateway(m) => (StatusCode::BAD_GATEWAY, m).into_response(),
            ApiError::StepUpRequired(body) => (StatusCode::FORBIDDEN, body).into_response(),
            ApiError::FreshLoginRequired {
                login_url,
                link_first,
            } => {
                let body = match (login_url, link_first) {
                    (Some(login_url), _) => serde_json::json!({
                        "code": "fresh_login_required",
                        "message": "Log in again to enroll your first passkey (within 5 minutes \
                                    of signing in).",
                        "login_url": login_url,
                    }),
                    (None, message) => serde_json::json!({
                        "code": "fresh_login_required",
                        "message": message.unwrap_or_else(|| "Log in again to enroll your \
                            first passkey.".to_string()),
                    }),
                };
                (StatusCode::FORBIDDEN, Json(body)).into_response()
            }
            ApiError::Coded {
                status,
                code,
                message,
            } => (status, Json(CodedError { code, message })).into_response(),
            ApiError::IdempotencyKeyInProgress => (
                StatusCode::CONFLICT,
                [(
                    header::RETRY_AFTER,
                    HeaderValue::from(START_RETRY_AFTER_SECS),
                )],
                Json(serde_json::json!({
                    "code": "idempotency_key_in_progress",
                    "message": "another request with this Idempotency key is being handled now; \
                                if none of them has given you an answer, send the same request \
                                again in a moment",
                })),
            )
                .into_response(),
            ApiError::IdempotencyKeyReused(run) => (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "code": IDEMPOTENCY_KEY_REUSED,
                    "message": format!(
                        "this Idempotency key started run `{}` with another request, so nothing \
                         was started; use a new key to start another run",
                        run.0
                    ),
                    "run": run.0,
                })),
            )
                .into_response(),
            ApiError::Unavailable(m) => (StatusCode::SERVICE_UNAVAILABLE, m).into_response(),
            ApiError::Compile(body) => (StatusCode::BAD_REQUEST, body).into_response(),
            ApiError::TooManyRequests(m) => (StatusCode::TOO_MANY_REQUESTS, m).into_response(),
            ApiError::AskedTooOften {
                retry_after_secs,
                message,
            } => (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, HeaderValue::from(retry_after_secs))],
                message,
            )
                .into_response(),
            ApiError::SlotBusy { status, message } => (
                status,
                [(
                    header::RETRY_AFTER,
                    HeaderValue::from(SLOT_RETRY_AFTER_SECS),
                )],
                message,
            )
                .into_response(),
        }
    }
}

/// A JSON request body, as [`axum::Json`] reads it, except that a body that
/// parses but does not fit `T` (an unknown key under
/// `#[serde(deny_unknown_fields)]`, a missing or mistyped one) is
/// [`ApiError::BadRequest`] with serde's message, which names the key and
/// where it is, rather than axum's 422. Other rejections (no JSON content
/// type, a body that is not JSON) answer as `axum::Json`'s do.
pub struct StrictJson<T>(pub T);

impl<T, S> axum::extract::FromRequest<S> for StrictJson<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, Response> {
        use axum::extract::rejection::JsonRejection;
        match Json::<T>::from_request(req, state).await {
            Ok(Json(body)) => Ok(Self(body)),
            Err(JsonRejection::JsonDataError(e)) => {
                Err(ApiError::BadRequest(e.body_text()).into_response())
            }
            Err(e) => Err(e.into_response()),
        }
    }
}

/// A request body with refusals its handler makes before it reads any
/// store: an unknown field (every such type denies them), a name or value
/// out of its rules. The step-up guard runs [`check_body`] with it before it
/// asks for a passkey (flow audit 0.14.0 L45), so a body the handler would
/// refuse with 400 never asks; the handler applies the same rules.
pub trait BodyRules: serde::de::DeserializeOwned {
    /// Why the handler refuses this body with 400, if it does.
    fn refusal(&self) -> Option<String> {
        None
    }
}

/// `uri`'s query read as the handler's `Query<T>` reads it: 400 with
/// axum's text when it does not fit `T` (an unknown key under
/// `#[serde(deny_unknown_fields)]`, a missing or mistyped one), as the
/// handler answers.
pub fn check_query<T: serde::de::DeserializeOwned>(uri: &axum::http::Uri) -> Result<(), ApiError> {
    axum::extract::Query::<T>::try_from_uri(uri)
        .map(|_| ())
        .map_err(|e| ApiError::BadRequest(e.body_text()))
}

/// `bytes` read as [`StrictJson`] reads a body, then `T`'s
/// [`BodyRules::refusal`]: 400 with the handler's text either way.
pub fn check_body<T: BodyRules>(bytes: &[u8]) -> Result<(), ApiError> {
    let body: T = serde_json::from_slice(bytes).map_err(|e| {
        ApiError::BadRequest(format!(
            "Failed to deserialize the JSON body into the target type: {e}"
        ))
    })?;
    match body.refusal() {
        Some(why) => Err(ApiError::BadRequest(why)),
        None => Ok(()),
    }
}

/// How often one failing check logs the same error: a probe asks every few
/// seconds.
const UNREADY_LOG_EVERY: Duration = Duration::from_secs(60);

/// The most lines one check logs in [`UNREADY_LOG_EVERY`]. A changed error is
/// logged at once, and some texts differ each time (a port, a request id).
const UNREADY_LOG_MAX: usize = 5;

/// One check of a `/readyz`, on the server or the Data Depot. Anyone who can
/// reach the port reads the answer, and the error can name addresses and
/// buckets, so it goes to the log only.
pub(crate) struct ReadinessCheck {
    /// What the answer says of a failure: the check's name first.
    failed: &'static str,
    logged: Mutex<UnreadyLogged>,
}

/// What one check logged of its failures.
struct UnreadyLogged {
    /// When each of the last [`UNREADY_LOG_MAX`] lines was logged, the
    /// oldest first.
    at: [Option<Instant>; UNREADY_LOG_MAX],
    /// The error of the last line.
    error: String,
}

impl ReadinessCheck {
    pub(crate) const fn new(failed: &'static str) -> Self {
        Self {
            failed,
            logged: Mutex::new(UnreadyLogged {
                at: [None; UNREADY_LOG_MAX],
                error: String::new(),
            }),
        }
    }

    /// The 503 of a failure with `error`, which is logged when it differs
    /// from the last one this check logged, or a minute has passed since:
    /// at most [`UNREADY_LOG_MAX`] lines a minute.
    pub(crate) fn unready(&self, error: &dyn std::fmt::Display) -> Response {
        let error = error.to_string();
        if self.log_due(&error, Instant::now()) {
            tracing::error!(check = self.failed, %error, "readyz: a check failed");
        }
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{}. The error is in the log of this Pod", self.failed),
        )
            .into_response()
    }

    fn log_due(&self, error: &str, now: Instant) -> bool {
        let mut logged = self.logged.lock().unwrap_or_else(|p| p.into_inner());
        let a_minute_ago =
            |at: Option<Instant>| at.is_none_or(|at| now.duration_since(at) >= UNREADY_LOG_EVERY);
        let repeated = logged.error == error && !a_minute_ago(logged.at[UNREADY_LOG_MAX - 1]);
        if repeated || !a_minute_ago(logged.at[0]) {
            return false;
        }
        logged.at.rotate_left(1);
        logged.at[UNREADY_LOG_MAX - 1] = Some(now);
        logged.error = error.to_string();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a line per probe while a dependency is down, and one check's
    /// failure keeping another's out of the log.
    #[test]
    fn a_failing_check_is_logged_once_a_minute_on_its_own() {
        let (db, store) = (ReadinessCheck::new("db"), ReadinessCheck::new("store"));
        let start = Instant::now();
        assert!(db.log_due("refused", start));
        assert!(!db.log_due("refused", start + Duration::from_secs(59)));
        assert!(store.log_due("refused", start + Duration::from_secs(59)));
        assert!(db.log_due("refused", start + UNREADY_LOG_EVERY));
    }

    /// Kills: a second, different failure hidden by the first one's minute,
    /// and an error whose text differs each time logged at every probe.
    #[test]
    fn a_changed_error_is_logged_at_once_up_to_five_lines_a_minute() {
        let db = ReadinessCheck::new("db");
        let start = Instant::now();
        let logged = |from: Instant| {
            (0..20)
                .filter(|port| db.log_due(&format!("port {port}: reset"), from))
                .count()
        };
        assert!(db.log_due("refused", start));
        assert_eq!(logged(start), UNREADY_LOG_MAX - 1);
        assert_eq!(logged(start + UNREADY_LOG_EVERY), UNREADY_LOG_MAX);
    }

    /// Kills: a store's text (its address) shown to whoever called, and a
    /// registry's refusal lost with it.
    #[test]
    fn a_store_error_is_a_500_and_a_refusal_keeps_its_words() {
        use scarab_forge::RegistryError;
        use scarab_identity::IdentityError;
        for failed in [
            ApiError::from(RegistryError::Store("db.internal: reset".into())),
            ApiError::from(IdentityError::Issuance("db.internal: reset".into())),
        ] {
            assert!(matches!(failed, ApiError::Db(_)));
        }
        let refused = ApiError::from(RegistryError::ReservedOrg("_x".into()));
        assert!(matches!(refused, ApiError::BadRequest(m) if m.contains("reserved")));
    }
}
