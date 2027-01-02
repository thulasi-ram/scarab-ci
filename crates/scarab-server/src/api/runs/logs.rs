//! Reading a Run's logs: the run-wide and per-Step streams, the raw
//! download, and the logs and status of shared services.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, Sse};
use axum::response::Response;
use axum::Json;
use futures::stream;
use futures::stream::{BoxStream, StreamExt};
use scarab_engine::{DbError, FilesRead, RunFileKind, RunId, StepId};
use scarab_identity::Action;
use serde::Deserialize;
use std::convert::Infallible;

use crate::api::runs::read::{service_status_dto, ServiceStatusDto};
use crate::auth::access_log::{note_attempt, note_object, note_resumed};
use crate::auth::still_allowed::until_refused;
use crate::auth::{authorize_scoped, authorize_scoped_caller};
use crate::base::closed_files::ClosedFiles;
use crate::base::error::ApiError;
use crate::base::run_facts::run_scope;
use crate::state::AppState;

/// Follow the logs of every step of a run
///
/// Server-Sent-Events of step **log bodies**: replays every
/// committed chunk of every step and attempt (decompressed from the object
/// store, indexed by Postgres offsets) in batches of up to 256 KiB, then — while
/// the run is still going — polls the durable index for new chunks. A terminal
/// run yields the full log and closes. Events carry ids like the per-step
/// route, but this route takes no cursor and no tail.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/logs",
    params(("id" = String, Path, description = "run id")),
    responses((status = 200, description = "SSE stream of step log output (`data` events), with `event: marker` for each note the server stored with the log (data `{\"kind\",\"reason\"?,\"text\"}`, an id like a data event's)"), (status = 410, description = "an admin deleted these logs before their retention ended"))
)]
pub(crate) async fn get_logs(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Sse<BoxStream<'static, Result<Event, Infallible>>>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Read, scope.as_ref()).await?;
    let status = st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    if status.is_terminal() {
        let closed = ClosedFiles::of(st.db.as_ref(), &run).await?;
        closed
            .refuse_all_of(st.db.as_ref(), &run, RunFileKind::Logs)
            .await?;
    }
    // Attempt ids repeat across steps ("a1"), so a run-wide cursor would be
    // ambiguous: this route sends ids but always replays from the start.
    crate::logs::log_stream::sse(
        &st.db,
        &st.logs,
        run,
        crate::logs::log_stream::Scope::Run,
        crate::logs::log_stream::Start::Full,
        !status.is_terminal(),
        until_refused(st.clone(), caller, Action::Read, scope),
    )
    .await
}

/// The `?attempt=` scope for a per-step log stream. Absent = the whole step
/// (all attempts, in order — the default the fold header shows).
#[derive(Debug, Deserialize)]
pub(crate) struct StepLogsQuery {
    #[serde(default)]
    attempt: Option<String>,
    /// Restrict to one of the step's co-located sidecar services (ADR-0058), by
    /// its index in the step's authored `services:` — reads the `service-{index}`
    /// container's stream instead of the step's own main container. Combines with
    /// `attempt` (a sidecar shares the step's attempts). Absent = the step's log.
    #[serde(default)]
    sidecar: Option<usize>,
    /// Resume after this cursor (`<attempt_id>:<next_seq>`, an event's `id`).
    /// Absent = the `Last-Event-ID` header, else no cursor.
    #[serde(default)]
    from: Option<String>,
    /// Without a cursor, replay from the stored chunk that holds the byte
    /// this many bytes before the end: at least this many bytes, or the whole
    /// log (clamped to 1 B..64 MiB). Absent = everything.
    #[serde(default)]
    tail: Option<u64>,
}

/// Follow the logs of one step
///
/// SSE of ONE step's log bodies, the source for the run detail's
/// per-step fold. Same machinery as the run-wide `/logs`, scoped to the step —
/// and, with `?attempt=`, to a single attempt so a rerun's earlier (failed)
/// output can be read in isolation. Replays committed chunks in batches of up
/// to 256 KiB, each `data` event with `id: <attempt_id>:<next_seq>`; resumes
/// from `?from=` or `Last-Event-ID`; `?tail=` cuts the replay to the last bytes
/// after an `event: truncated` (`{"skipped_bytes","total_bytes"}`). Live-tails
/// only when the run is still going AND the latest attempt is in scope
/// (historical attempts are immutable). Read at the run's tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/logs",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        ("attempt" = Option<String>, Query, description = "restrict to one attempt id (default = all)"),
        ("sidecar" = Option<usize>, Query, description = "restrict to a sidecar service by its index in the step's services (default = the step's main container)"),
        ("from" = Option<String>, Query, description = "resume after this cursor (`<attempt_id>:<next_seq>`, an event id); default = the Last-Event-ID header"),
        ("tail" = Option<u64>, Query, description = "without a cursor, replay from the stored chunk that holds the byte this many bytes before the end: at least this many bytes, or the whole log (clamped to 1..67108864)")
    ),
    responses(
        (status = 200, description = "SSE stream of this step's log output (`data` events), with `event: marker` for each note the server stored with the log (data `{\"kind\",\"reason\"?,\"text\"}`, an id like a data event's)"),
        (status = 400, description = "malformed cursor, or a cursor naming an attempt outside the selection"),
        (status = 410, description = "an admin deleted these logs before their retention ended"),
        (status = 404, description = "no such run or step")
    )
)]
pub(crate) async fn get_step_logs(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    Query(q): Query<StepLogsQuery>,
) -> Result<Sse<BoxStream<'static, Result<Event, Infallible>>>, ApiError> {
    let run = RunId(id);
    let step = StepId(step);
    note_what(q.attempt.as_deref(), q.sidecar, q.from.is_some());
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Read, scope.as_ref()).await?;
    let status = st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    let sr = st
        .db
        .steps_of_run(&run)
        .await?
        .into_iter()
        .find(|s| s.step == step)
        .ok_or(ApiError::NotFound)?;
    let cursor = crate::logs::log_stream::cursor_from(q.from.as_deref(), &headers)?;

    let pinned = match &q.attempt {
        Some(a) => {
            let aid = scarab_engine::AttemptId(a.clone());
            if !sr.attempts.iter().any(|x| x.id == aid) {
                return Err(ApiError::NotFound);
            }
            Some(aid)
        }
        None => None,
    };

    let closed = ClosedFiles::of(st.db.as_ref(), &run).await?;
    match &pinned {
        Some(attempt) => {
            closed.refuse(RunFileKind::Logs, FilesRead::Attempt(&step, Some(attempt)))?
        }
        None if status.is_terminal() => {
            closed.refuse_all_in(RunFileKind::Logs, std::slice::from_ref(&sr))?
        }
        None => {}
    }

    // Sidecar logs (ADR-0058) are stored under a synthetic step id
    // (`{step}::service-{i}`) but keyed on the step's REAL attempt ids (a sidecar
    // shares the step's Pod + Attempt), so only the read key changes.
    let read_step = match q.sidecar {
        Some(i) => crate::logs::sidecar_stream_key(&step, i),
        None => step.clone(),
    };

    // Live-tail only if the run is going AND the latest attempt is in scope.
    let latest_in_scope = match (&pinned, sr.attempts.last()) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(p), Some(latest)) => &latest.id == p,
    };
    crate::logs::log_stream::sse(
        &st.db,
        &st.logs,
        run,
        crate::logs::log_stream::Scope::Step {
            step,
            read_step,
            pinned,
        },
        crate::logs::log_stream::start_of(cursor, q.tail),
        !status.is_terminal() && latest_in_scope,
        until_refused(st.clone(), caller, Action::Read, scope),
    )
    .await
}

/// For the access log: which of a Step's logs a request asks for, as it asks.
fn note_what(attempt: Option<&str>, sidecar: Option<usize>, resumed: bool) {
    if let Some(attempt) = attempt {
        note_attempt(attempt);
    }
    if let Some(sidecar) = sidecar {
        note_object(|| format!("sidecar {sidecar}"));
    }
    if resumed {
        note_resumed();
    }
}

/// The selector for a raw log download: the attempt id, default the Step's
/// latest attempt.
#[derive(Debug, Deserialize)]
pub(crate) struct RawLogsQuery {
    #[serde(default)]
    attempt: Option<String>,
    #[serde(default)]
    sidecar: Option<usize>,
    /// `none`: the stored output bytes only, no marker lines.
    #[serde(default)]
    markers: Option<String>,
}

/// Whether a raw download writes marker lines: yes, unless `?markers=none`.
/// Any other value is a 400.
fn raw_markers(q: Option<&str>) -> Result<bool, ApiError> {
    match q {
        None | Some("lines") => Ok(true),
        Some("none") => Ok(false),
        Some(other) => Err(ApiError::BadRequest(format!(
            "markers must be `none` or `lines`, not {other:?}"
        ))),
    }
}

/// The header a raw download carries: how many marker rows the stored log
/// has, whether or not their lines are in the body.
pub const LOG_MARKERS_HEADER: &str = "x-scarab-log-markers";

/// `s` cut to 64 characters, each one not an ASCII letter, digit, `-` or `_`
/// replaced by `_`: safe inside a quoted `Content-Disposition` filename.
fn ascii_filename_part(s: &str) -> String {
    s.chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The download filename for one try's raw log: ASCII from the run id and the
/// try number only (a step id is user-authored text).
fn raw_log_filename(run: &RunId, try_no: usize, sidecar: Option<usize>) -> String {
    let safe = ascii_filename_part(&run.0);
    match sidecar {
        Some(i) => format!("scarab-{safe}-try{try_no}-sidecar{i}.log"),
        None => format!("scarab-{safe}-try{try_no}.log"),
    }
}

/// The download filename for one shared service instance's raw log: the run
/// id and the service name with every character outside `[A-Za-z0-9_-]`
/// replaced, and the Take.
fn raw_service_log_filename(run: &RunId, service: &str, take: i64) -> String {
    format!(
        "scarab-{}-{}-take{take}.log",
        ascii_filename_part(&run.0),
        ascii_filename_part(service)
    )
}

/// One stored log stream as a plain-text attachment, streamed in row order
/// from the object store with the next bodies fetched ahead
/// ([`LogService::read_chunks`]). A marker row is written as
/// `\n[scarab] <text>\n` unless `markers` is false (`?markers=none`: the
/// stored output bytes exactly); the count of marker rows is in the
/// [`LOG_MARKERS_HEADER`] either way. Shared by the step and the service raw
/// routes.
async fn raw_log_response(
    st: &AppState,
    run: &RunId,
    read_step: &StepId,
    attempt: &scarab_engine::AttemptId,
    filename: &str,
    markers: bool,
) -> Result<Response, ApiError> {
    let index = st.logs.chunks(run, read_step, attempt).await?;
    let marker_count = index.iter().filter(|r| !r.is_output()).count();
    let index: Vec<_> = index
        .into_iter()
        .filter(|r| markers || r.is_output())
        .collect();
    let lines: Vec<Option<Vec<u8>>> = index
        .iter()
        .map(|r| (!r.is_output()).then(|| crate::logs::marker_line(r)))
        .collect();
    let mut bodies = st
        .logs
        .read_chunks(index)
        .zip(stream::iter(lines))
        .map(|(body, line)| match line {
            Some(line) => Ok(line),
            None => body,
        });
    // The first row is read before the response starts, so a missing body
    // is a 500 rather than a short download; a later one aborts the body.
    let first = bodies.next().await.transpose()?;
    let rest = bodies.map(|item| {
        item.map(Bytes::from)
            .map_err(|e| std::io::Error::other(e.to_string()))
    });
    let body = stream::iter(first.map(|b| Ok::<_, std::io::Error>(Bytes::from(b)))).chain(rest);
    Response::builder()
        .header(LOG_MARKERS_HEADER, marker_count.to_string())
        .header(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )
        .header(
            axum::http::header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )
        // The bytes are a step's or a service's output: a browser must not
        // sniff them into HTML or script.
        .header(axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(axum::body::Body::from_stream(body))
        // The headers are built here, not sent: a failure is the server's.
        .map_err(|e| ApiError::Db(DbError::Other(format!("raw log response: {e}"))))
}

/// Download the log of one try of a step
///
/// One try's whole log as a plain-text download, streamed chunk by chunk from
/// the object store (no tail, no cut). `?sidecar=` reads that sidecar's log for
/// the same try. Same authz as the SSE route. Read at the run's tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/logs/raw",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        ("attempt" = Option<String>, Query, description = "the attempt id (for example `a1`, from `steps[].attempt_list[].id` of `GET /v1/runs/{id}`), not a number; default = the step's latest attempt"),
        ("sidecar" = Option<usize>, Query, description = "a sidecar service by its index in the step's services (default = the step's main container)"),
        ("markers" = Option<String>, Query, description = "`none`: the stored output bytes exactly, with no `[scarab] …` marker lines; default: marker rows are written as `[scarab] <text>` lines")
    ),
    responses(
        (status = 200, description = "the try's log as text/plain, sent as an attachment; the X-Scarab-Log-Markers header counts the log's marker rows", content_type = "text/plain"),
        (status = 400, description = "`markers` is not `none` or `lines`"),
        (status = 410, description = "an admin deleted these logs before their retention ended"),
        (status = 404, description = "no such run or step, the step has no attempt yet, or `attempt` is not one of the step's attempt ids (the message lists them)")
    )
)]
pub(crate) async fn get_step_logs_raw(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    Query(q): Query<RawLogsQuery>,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let step = StepId(step);
    note_what(q.attempt.as_deref(), q.sidecar, false);
    let scope = run_scope(st.db.as_ref(), &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    let sr = st
        .db
        .steps_of_run(&run)
        .await?
        .into_iter()
        .find(|s| s.step == step)
        .ok_or(ApiError::NotFound)?;
    let ids = || {
        sr.attempts
            .iter()
            .map(|a| a.id.0.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let try_no = match &q.attempt {
        None => {
            if sr.attempts.is_empty() {
                return Err(ApiError::NotFoundWith(
                    "the step has no attempt yet".to_string(),
                ));
            }
            sr.attempts.len()
        }
        Some(given) => sr
            .attempts
            .iter()
            .position(|a| a.id.0 == *given)
            .map(|i| i + 1)
            .ok_or_else(|| {
                ApiError::NotFoundWith(format!(
                    "no attempt `{given}`: `attempt` takes an attempt id (for example `a1`), \
                     not a number. This step's attempt ids: {}",
                    ids()
                ))
            })?,
    };
    let attempt = sr.attempts[try_no - 1].id.clone();
    note_attempt(&attempt.0);
    ClosedFiles::of(st.db.as_ref(), &run)
        .await?
        .refuse(RunFileKind::Logs, FilesRead::Attempt(&step, Some(&attempt)))?;
    let read_step = match q.sidecar {
        Some(i) => crate::logs::sidecar_stream_key(&step, i),
        None => step.clone(),
    };
    let filename = raw_log_filename(&run, try_no, q.sidecar);
    let markers = raw_markers(q.markers.as_deref())?;
    raw_log_response(&st, &run, &read_step, &attempt, &filename, markers).await
}

/// List a run's shared services
///
/// The shared services of a run's **current Take**, name-ordered —
/// each with its lifecycle status, for the run detail's Services panel beside the
/// DAG. A shared service is not a DAG node, so it is never folded into the step
/// list. Read at the run's tenant. Empty when the pipeline declares no shared
/// services.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/services",
    params(("id" = String, Path, description = "run id")),
    responses((status = 200, body = [ServiceStatusDto]), (status = 404, description = "no such run"))
)]
pub(crate) async fn get_services(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<ServiceStatusDto>>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    let services = st.db.run_services(&run).await?;
    // Surface the current Take's instances (a Rerun's prior Take is being torn
    // down); `run_services` folds every Take, so pick `max(take)`.
    let current = services.iter().map(|s| s.take).max();
    Ok(Json(
        services
            .iter()
            .filter(|s| Some(s.take) == current)
            .map(service_status_dto)
            .collect(),
    ))
}

/// The `?take=` scope for a shared-service log stream. Absent = the current Take.
#[derive(Debug, Deserialize)]
pub(crate) struct ServiceLogsQuery {
    #[serde(default)]
    take: Option<i64>,
    /// Resume after this cursor (`t<take>:<next_seq>`, an event's `id`).
    /// Absent = the `Last-Event-ID` header, else no cursor.
    #[serde(default)]
    from: Option<String>,
    /// Without a cursor, replay from the stored chunk that holds the byte
    /// this many bytes before the end.
    #[serde(default)]
    tail: Option<u64>,
}

/// Follow the logs of a shared service
///
/// SSE of ONE shared service's log output, the source for the
/// run detail's Services panel "logs" view. Best-effort, the SAME reliability
/// class and pipeline as step logs: replays committed chunks then
/// live-tails while the run is still going. `?take=` reads an older Take's
/// instance in isolation; absent = the current Take. Read at the run's tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/services/{service}/logs",
    params(
        ("id" = String, Path, description = "run id"),
        ("service" = String, Path, description = "declared service name"),
        ("take" = Option<i64>, Query, description = "restrict to one Take generation (default = current)"),
        ("from" = Option<String>, Query, description = "resume after this cursor (an event id); default = the Last-Event-ID header"),
        ("tail" = Option<u64>, Query, description = "without a cursor, replay from the stored chunk that holds the byte this many bytes before the end: at least this many bytes, or the whole log (clamped to 1..67108864)")
    ),
    responses(
        (status = 200, description = "SSE stream of this service's log output (`data` events), with `event: marker` for each note the server stored with the log (data `{\"kind\",\"reason\"?,\"text\"}`, an id like a data event's)"),
        (status = 400, description = "malformed cursor, or a cursor for another Take"),
        (status = 410, description = "an admin deleted these logs before their retention ended"),
        (status = 404, description = "no such run or service")
    )
)]
pub(crate) async fn get_service_logs(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, service)): Path<(String, String)>,
    Query(q): Query<ServiceLogsQuery>,
) -> Result<Sse<BoxStream<'static, Result<Event, Infallible>>>, ApiError> {
    if q.from.is_some() {
        note_resumed();
    }
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Read, scope.as_ref()).await?;
    let status = st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    let services = st.db.run_services(&run).await?;
    let take = service_take(&services, &service, q.take)?;
    ClosedFiles::of(st.db.as_ref(), &run)
        .await?
        .refuse(RunFileKind::Logs, FilesRead::Take(take))?;
    let (step, attempt) = crate::logs::service_stream_key(&service, take);
    note_attempt(&attempt.0);
    let cursor = crate::logs::log_stream::cursor_from(q.from.as_deref(), &headers)?;
    crate::logs::log_stream::sse(
        &st.db,
        &st.logs,
        run,
        crate::logs::log_stream::Scope::Fixed { step, attempt },
        crate::logs::log_stream::start_of(cursor, q.tail),
        !status.is_terminal(),
        until_refused(st.clone(), caller, Action::Read, scope),
    )
    .await
}

/// The `?take=` scope for a shared service's raw log. Absent = the current Take.
#[derive(Debug, Deserialize)]
pub(crate) struct ServiceRawLogsQuery {
    #[serde(default)]
    take: Option<i64>,
    /// `none`: the stored output bytes only, no marker lines.
    #[serde(default)]
    markers: Option<String>,
}

/// The shared service instance a log route reads: a requested Take, else the
/// current (`max`) one. 404 when the run declares no such service (or not at
/// that Take).
fn service_take(
    services: &[scarab_engine::RunService],
    service: &str,
    take: Option<i64>,
) -> Result<i64, ApiError> {
    let take = match take {
        Some(t) => t,
        None => services
            .iter()
            .filter(|s| s.name == service)
            .map(|s| s.take)
            .max()
            .ok_or(ApiError::NotFound)?,
    };
    if !services.iter().any(|s| s.name == service && s.take == take) {
        return Err(ApiError::NotFound);
    }
    Ok(take)
}

/// Download the log of a shared service
///
/// One shared service instance's whole log as a plain-text download, streamed
/// chunk by chunk from the object store (no tail, no cut), the counterpart of
/// the step raw route. `?take=` reads an older Take's instance; absent = the
/// current Take. Same authz as the SSE route. Read at the run's tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/services/{service}/logs/raw",
    params(
        ("id" = String, Path, description = "run id"),
        ("service" = String, Path, description = "declared service name"),
        ("take" = Option<i64>, Query, description = "restrict to one Take generation (default = current)"),
        ("markers" = Option<String>, Query, description = "`none`: the stored output bytes exactly, with no `[scarab] …` marker lines; default: marker rows are written as `[scarab] <text>` lines")
    ),
    responses(
        (status = 200, description = "the service's log as text/plain, sent as an attachment; the X-Scarab-Log-Markers header counts the log's marker rows", content_type = "text/plain"),
        (status = 400, description = "`markers` is not `none` or `lines`"),
        (status = 410, description = "an admin deleted these logs before their retention ended"),
        (status = 404, description = "no such run, or no such service (at that Take)")
    )
)]
pub(crate) async fn get_service_logs_raw(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, service)): Path<(String, String)>,
    Query(q): Query<ServiceRawLogsQuery>,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    let services = st.db.run_services(&run).await?;
    let take = service_take(&services, &service, q.take)?;
    ClosedFiles::of(st.db.as_ref(), &run)
        .await?
        .refuse(RunFileKind::Logs, FilesRead::Take(take))?;
    let (step, attempt) = crate::logs::service_stream_key(&service, take);
    note_attempt(&attempt.0);
    let filename = raw_service_log_filename(&run, &service, take);
    let markers = raw_markers(q.markers.as_deref())?;
    raw_log_response(&st, &run, &step, &attempt, &filename, markers).await
}
