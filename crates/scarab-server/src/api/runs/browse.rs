//! Browsing what a Run produced: artifacts, Step results, what an attempt
//! consumed, and the files of a Step's Workspace Snapshot.

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::Json;
use scarab_engine::{AttemptId, Db, FilesRead, RunFileKind, RunId, StepId};
use scarab_identity::Action;
use scarab_storage::ChunkedRead;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use utoipa::ToSchema;

use super::read::file_params::declared_file_path;
use crate::auth::{access_log, authorize_scoped, authorize_scoped_caller};
use crate::base::closed_files::ClosedFiles;
use crate::base::error::ApiError;
use crate::base::run_facts::run_scope;
use crate::depot::run_files::{open_run_file, ReadFailed};
use crate::launch::given::files::PinnedFile;
use crate::state::AppState;

/// One artifact **version** in a run's list (immutable per attempt).
/// `step`/`attempt` are the publishing provenance (empty strings on rows
/// written before attempts were recorded); `succeeded` is that attempt's verdict;
/// `of_record` marks the version the bare name-addressed download resolves
/// to — the latest successful version of that name.
#[derive(Debug, Serialize, ToSchema)]
pub struct ArtifactDto {
    pub name: String,
    pub size: u64,
    pub content_type: String,
    pub step: String,
    pub attempt: String,
    pub succeeded: bool,
    pub of_record: bool,
}

/// The of-record version per name (ADR-0056): the latest **successful**
/// version — a consumer fetching by bare name must never silently receive a
/// failed attempt's partial file. `artifacts_of_run` returns rows
/// name-then-created_at ordered, so the last successful row per name wins.
fn of_record_index(
    artifacts: &[scarab_engine::ArtifactRecord],
) -> std::collections::HashMap<String, usize> {
    let mut idx = std::collections::HashMap::new();
    for (i, a) in artifacts.iter().enumerate() {
        if a.succeeded {
            idx.insert(a.meta.name.clone(), i);
        }
    }
    idx
}

/// List a run's artifact versions. Read at the run's tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/artifacts",
    params(("id" = String, Path, description = "run id")),
    responses(
        (status = 200, body = [ArtifactDto]),
        (status = 410, description = "an admin deleted these artifacts before their retention ended"),
        (status = 404, description = "no such run")
    )
)]
pub(crate) async fn list_artifacts(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<ArtifactDto>>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    let status = st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    let closed = ClosedFiles::of(st.db.as_ref(), &run).await?;
    let mut artifacts = st.db.artifacts_of_run(&run).await?;
    artifacts.retain(|a| !closed.closes(RunFileKind::Artifacts, &a.step, &a.attempt));
    if artifacts.is_empty() && status.is_terminal() {
        closed
            .refuse_all_of(st.db.as_ref(), &run, RunFileKind::Artifacts)
            .await?;
    }
    let of_record = of_record_index(&artifacts);
    Ok(Json(
        artifacts
            .iter()
            .enumerate()
            .map(|(i, a)| ArtifactDto {
                name: a.meta.name.clone(),
                size: a.meta.size,
                content_type: a.meta.content_type.clone(),
                step: a.step.0.clone(),
                attempt: a.attempt.0.clone(),
                succeeded: a.succeeded,
                of_record: of_record.get(&a.meta.name) == Some(&i),
            })
            .collect(),
    ))
}

/// Version selector for an artifact download (ADR-0056): omitted → the
/// of-record resolution (latest successful version); `step`+`attempt` → that
/// exact version (how a Take view reads a shadowed or failed-attempt file).
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ArtifactVersionQuery {
    pub step: Option<String>,
    pub attempt: Option<String>,
}

/// Download an artifact
///
/// Streams through the server (a
/// presigned-URL fast path can replace this when the store backend supports
/// signing). Read at the run's tenant; immutable content. The bare name
/// resolves to the latest SUCCESSFUL version; `?step=&attempt=`
/// pins an exact version.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/artifacts/{name}",
    params(
        ("id" = String, Path, description = "run id"),
        ("name" = String, Path, description = "artifact name (may contain slashes)"),
        ArtifactVersionQuery
    ),
    responses(
        (status = 200, description = "the artifact bytes"),
        (status = 410, description = "an admin deleted these artifacts before their retention ended"),
        (status = 404, description = "no such artifact"),
        (status = 429, description = "the caller has as many artifact and workspace file downloads in progress on this server as allowed; try again after `Retry-After`"),
        (status = 503, description = "the artifact store could not be read now, or this server is sending as many files as it allows (with `Retry-After`)")
    )
)]
pub(crate) async fn download_artifact(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, name)): Path<(String, String)>,
    Query(version): Query<ArtifactVersionQuery>,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    // A download slot before any read; the body holds it (git-bug b2ce2d6).
    let slot = st.take_browse_download_slot(&caller.subject)?;
    let store = st.artifact_store.as_ref().ok_or(ApiError::NotFound)?;
    let artifacts = st.db.artifacts_of_run(&run).await?;
    let artifact = match (&version.step, &version.attempt) {
        (Some(step), Some(attempt)) => artifacts
            .iter()
            .find(|a| a.meta.name == name && a.step.0 == *step && a.attempt.0 == *attempt),
        _ => of_record_index(&artifacts)
            .get(&name)
            .map(|&i| &artifacts[i]),
    };
    let closed = ClosedFiles::of(st.db.as_ref(), &run).await?;
    let Some(artifact) = artifact else {
        closed
            .refuse_all_of(st.db.as_ref(), &run, RunFileKind::Artifacts)
            .await?;
        return Err(ApiError::NotFound);
    };
    closed.refuse(
        RunFileKind::Artifacts,
        FilesRead::Attempt(&artifact.step, Some(&artifact.attempt)),
    )?;
    access_log::note_step(&artifact.step.0);
    access_log::note_attempt(&artifact.attempt.0);
    let read = store
        .open(&artifact.meta.object_key)
        .await
        .map_err(browse_read_error)?;
    let mut resp = streamed(slot, read);
    let content_type = axum::http::HeaderValue::from_str(&artifact.meta.content_type).unwrap_or(
        axum::http::HeaderValue::from_static("application/octet-stream"),
    );
    let pdf = is_pdf(&artifact.meta.content_type);
    let h = resp.headers_mut();
    h.insert(axum::http::header::CONTENT_TYPE, content_type);
    // A Step writes the artifact, and its type comes from the file name, so
    // an HTML or SVG report is shown in the browser on this server's
    // origin. The sandbox keeps its scripts from running there; the page
    // still renders. `allow-same-origin` keeps the page on this origin, so
    // a report's own CSS and images (other artifacts of the Run) load with
    // the viewer's session cookie; it lets scripts act as this origin only
    // together with `allow-scripts`, which is never sent. Forms and popups
    // stay blocked. A PDF gets no sandbox: browsers refuse to show a
    // sandboxed PDF, and a PDF viewer runs no page script on this origin.
    // `nosniff` on every type keeps a browser from reading HTML into bytes
    // sent as another type (a `.pdf` that holds HTML stays a broken PDF).
    if !pdf {
        h.insert(
            axum::http::header::CONTENT_SECURITY_POLICY,
            axum::http::HeaderValue::from_static("sandbox allow-same-origin"),
        );
    }
    h.insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        axum::http::HeaderValue::from_static("nosniff"),
    );
    Ok(resp)
}

/// Whether `content_type` is `application/pdf`, parameters aside.
fn is_pdf(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|essence| essence.trim().eq_ignore_ascii_case("application/pdf"))
}

/// Download the file a Run took for a file input
///
/// Download the file a Run took for its file input `name`. The bytes are
/// read from the Run's own copy in the Data Depot (the tree root stored
/// while the Run was created), never from the upload, and checked against
/// the SHA-256 and size the Run recorded. Read at the Run's tenant. Always
/// an attachment: the file is untrusted and is never shown inline.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/params/{name}/file",
    params(
        ("id" = String, Path, description = "run id"),
        ("name" = String, Path, description = "the name of the Run's `type: file` input")
    ),
    responses(
        (status = 200, description = "the file's bytes, as `application/octet-stream` with \
            `Content-Disposition: attachment` and the file's name", content_type = "application/octet-stream"),
        (status = 403, description = "the caller may not read the Run"),
        (status = 404, description = "no such Run, or the Run has no file input `name`"),
        (status = 410, description = "the file has expired (it is kept 14 days after the Run ends), or an admin deleted it before"),
        (status = 429, description = "the caller has as many file downloads in progress on this server as allowed; try again after `Retry-After`"),
        (status = 503, description = "this server has no Data Depot to read the file from, could not read it now, or is sending as many files as it allows (with `Retry-After`). A download's own slots: downloads never use up the slots uploads and dispatches take")
    )
)]
pub(crate) async fn download_file_input(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Read, scope.as_ref()).await?;
    // A download takes a per-person and per-replica download slot before
    // any read, and its body holds the slot (and the read from the store)
    // until the client has the file.
    let slot = st.take_download_slot(&caller.principal.subject)?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    let stored = PinnedFile::of(&st.db.run_params(&run).await?, &name).ok_or(ApiError::NotFound)?;
    ClosedFiles::of(st.db.as_ref(), &run)
        .await?
        .refuse(RunFileKind::UploadedFiles, FilesRead::OfTheRun)?;
    let path = declared_file_path(st.db.run_ir(&run).await?, &name).ok_or(ApiError::NotFound)?;
    let root = st
        .db
        .run_file_roots(&run)
        .await?
        .into_iter()
        .find(|r| r.param == name && r.path == path)
        .ok_or(ApiError::NotFound)?
        .root;
    let cas = st.run_file_reader().ok_or_else(|| {
        ApiError::Unavailable("this server has no Data Depot to read the file from".into())
    })?;
    let (blob, read) = open_run_file(cas, scarab_storage::TreeHash(root), &path)
        .await
        .inspect_err(|e| {
            if let ReadFailed::Store(e) = e {
                tracing::warn!(run = %run.0, param = %name, error = %e, "file download: could not read the file");
            }
        })
        .map_err(ApiError::from)?;
    // The file streams from the store, so its bytes are checked in two
    // places. Before the first byte: a blob's address is the SHA-256 of
    // its bytes, so a blob whose address or length is not the Run's record
    // is refused with 500. As it streams: the bytes are hashed and counted
    // against the record, the last chunk held back until they match, and a
    // read past the recorded size fails at once, so a store that hands out
    // other bytes cuts the body short and never fills `Content-Length` with
    // them. The store's own read is checked against the address too; this
    // check is kept anyway, so the Run's record does not rest on each
    // store keeping that promise (a second SHA-256 over at most the upload
    // cap).
    if blob.0 != stored.sha256() || read.size().is_some_and(|len| len != stored.size()) {
        return Err(ApiError::Internal(
            "the stored file does not match the SHA-256 and size the Run recorded".into(),
        ));
    }
    let read = read.verified(stored.sha256(), Some(stored.size()));
    attachment(slot.into_body(read), stored.size(), stored.filename())
}

/// How much of a workspace file is read to decide whether it is text.
const SNIFF_BYTES: usize = 64 * 1024;

/// `read` as a response body, chunk by chunk, with `Content-Length` when
/// the store said the length. The body holds `slot` and lets go of it and
/// the read when the client does not take its next chunk in time, and a
/// read error ends it with an error
/// ([`AppState::take_browse_download_slot`]).
fn streamed(slot: crate::state::DownloadSlot, read: ChunkedRead) -> Response {
    let len = read.size();
    let mut resp = slot.into_body(read).into_response();
    if let Some(len) = len {
        resp.headers_mut()
            .insert(axum::http::header::CONTENT_LENGTH, len.into());
    }
    resp
}

/// A store error met while browsing an artifact or a Workspace Snapshot,
/// before any byte is sent (git-bug 16d3986): NotFound is 404, as the
/// object is not there. Any other error is the store not answering (an S3
/// or Data Depot outage), so it is 503 as for a Run's file input
/// ([`ReadFailed::Store`]), and its text, which may name the store's
/// address, is logged and never sent.
fn browse_read_error(e: scarab_storage::StorageError) -> ApiError {
    match e {
        scarab_storage::StorageError::NotFound => ApiError::NotFound,
        other => {
            tracing::warn!(error = %other, "browse: could not read from the store");
            ReadFailed::Store(other).into()
        }
    }
}

impl From<ReadFailed> for ApiError {
    fn from(e: ReadFailed) -> Self {
        match e {
            ReadFailed::NoEntry => ApiError::NotFound,
            ReadFailed::Expired => {
                ApiError::Gone("the file has expired; it is kept 14 days after the Run ends".into())
            }
            ReadFailed::Store(_) => {
                ApiError::Unavailable("the file could not be read now; try again later".into())
            }
        }
    }
}

/// `body`, `size` bytes, as a download named `filename` that a browser
/// never renders: octet-stream, `nosniff`, a sandboxing CSP, never cached.
fn attachment(body: Body, size: u64, filename: &str) -> Result<Response, ApiError> {
    use axum::http::{header, HeaderValue};
    let disposition = HeaderValue::from_str(&content_disposition(filename))
        .map_err(|e| ApiError::Internal(format!("download filename: {e}")))?;
    let mut resp = body.into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    h.insert(header::CONTENT_DISPOSITION, disposition);
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(resp)
}

/// `attachment` with the name twice (RFC 6266): `filename` an ASCII
/// fallback, each character outside `[A-Za-z0-9._-]` replaced by `_` and
/// cut to 64; `filename*` the UTF-8 name percent-encoded (RFC 8187), every
/// byte outside `[A-Za-z0-9._~-]` encoded. Neither can hold a quote, a
/// backslash, CR or LF.
pub(crate) fn content_disposition(filename: &str) -> String {
    let ascii: String = filename
        .chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ascii = if ascii.trim_matches('.').is_empty() {
        "file".to_string()
    } else {
        ascii
    };
    let mut encoded = String::with_capacity(filename.len() * 3);
    for b in filename.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'~') {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

/// One named result a step published — the `${{ outputs.<step>.<name> }}`
/// values, exposed read-only for the run detail Inspector. `type_name` is a
/// coarse JSON kind (string/number/bool/object/array/null) so the UI can badge it
/// without re-deriving.
#[derive(Debug, Serialize, ToSchema)]
pub struct StepResultDto {
    pub name: String,
    #[schema(value_type = Object)]
    pub value: serde_json::Value,
    pub type_name: String,
}

/// The coarse JSON kind of a result value, for the UI badge.
fn json_type_name(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// The `?attempt=` selector shared by the attempt-scoped evidence reads
/// (ADR-0056): omitted → the step's latest evidence; present → that attempt's
/// immutable copy.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AttemptQuery {
    pub attempt: Option<String>,
}

/// Get a step's named results
///
/// The read side of the results-ingest
/// write path (`POST …/steps/{step}/results`): the Inspector's Results tab,
/// and the source the Outputs view derives from. Bare = latest evidence;
/// `?attempt=` = that attempt's immutable copy. Read at the run's
/// tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/results",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        AttemptQuery
    ),
    responses((status = 200, body = [StepResultDto]), (status = 404, description = "no such run or step"))
)]
pub(crate) async fn get_step_results(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    Query(q): Query<AttemptQuery>,
) -> Result<Json<Vec<StepResultDto>>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    let step = StepId(step);
    // A `{step}` that names no step of the run (an unknown key, another
    // run's key, an unknown id) is a 404, not an empty list.
    if st.db.step_key(&run, &step).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    // `?attempt=` scopes to one attempt's immutable evidence (ADR-0056) — how
    // a Take view reads a superseded attempt; bare reads the latest evidence.
    let results = match q.attempt {
        Some(a) => st.db.attempt_results(&run, &step, &AttemptId(a)).await?,
        None => st.db.step_results(&run, &step).await?,
    };
    Ok(Json(
        results
            .into_iter()
            .map(|(name, value)| StepResultDto {
                type_name: json_type_name(&value).to_string(),
                name,
                value,
            })
            .collect(),
    ))
}

/// What an attempt consumed: the map `upstream step id → attempt
/// id` stamped at its launch — the durable answer to "which generation of
/// `build` did `test` actually build on?" after a mid-run restart leaves the
/// run a patchwork of attempt generations. `attempt` names the attempt the
/// map belongs to; empty map = nothing recorded (no upstream evidence, or a
/// attempt from before consumption was recorded).
#[derive(Debug, Serialize, ToSchema)]
pub struct ConsumedDto {
    pub attempt: String,
    pub consumed: std::collections::BTreeMap<String, String>,
}

/// What an attempt of a step consumed
///
/// Bare = the attempt behind the
/// step's current evidence; `?attempt=` = that attempt. Read at the run's
/// tenant. Fetched lazily by the step pane's Outputs tab — deliberately NOT
/// part of the polled run-status DTO.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/consumed",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        AttemptQuery
    ),
    responses((status = 200, body = ConsumedDto), (status = 404, description = "no such run or no attempt"))
)]
pub(crate) async fn get_attempt_consumed(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    Query(q): Query<AttemptQuery>,
) -> Result<Json<ConsumedDto>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    let step = StepId(step);
    let attempt = match q.attempt {
        Some(a) => AttemptId(a),
        None => st
            .db
            .step_evidence_attempt(&run, &step)
            .await?
            .ok_or(ApiError::NotFound)?,
    };
    let consumed = st.db.attempt_consumed(&run, &step, &attempt).await?;
    Ok(Json(ConsumedDto {
        attempt: attempt.0,
        consumed,
    }))
}

/// One entry in a workspace directory listing — the merkle-tree children under a
/// step's output snapshot.
#[derive(Debug, Serialize, ToSchema)]
pub struct WorkspaceEntryDto {
    pub name: String,
    /// `"dir"` (a sub-tree), `"file"` (a blob), or `"symlink"` (a blob whose
    /// content is the link target path, marked by the symlink file-type bits in
    /// the entry mode — the CAS keeps git's representation).
    pub kind: String,
    /// The link target path — present only when `kind` is `"symlink"`. The
    /// target is reported verbatim from the snapshot; it may point outside the
    /// snapshot or at nothing (a dangling link).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// A directory listing within a step's output workspace snapshot.
#[derive(Debug, Serialize, ToSchema)]
pub struct WorkspaceListing {
    /// The path listed (empty string = snapshot root).
    pub path: String,
    /// `false` when the step produced no snapshot (e.g. a still-running step, a
    /// gate, or the local executor which doesn't snapshot). `entries` is empty.
    pub available: bool,
    pub entries: Vec<WorkspaceEntryDto>,
}

/// The `?path=` sub-path within a step's workspace snapshot (default = root),
/// plus the `?attempt=` evidence selector (ADR-0056).
#[derive(Debug, Deserialize)]
pub(crate) struct WorkspacePathQuery {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    attempt: Option<String>,
}

/// Split a browse path into clean, non-empty segments — rejecting any `.`/`..`
/// so a listing/fetch can never escape the snapshot root.
fn workspace_segments(path: &str) -> Result<Vec<String>, ApiError> {
    let mut segs = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(ApiError::NotFound);
        }
        segs.push(part.to_string());
    }
    Ok(segs)
}

/// For the access log: the file or folder a request asks for, and the Attempt if
/// it names one. They are in the query, which the log never has.
fn note_path(q: &WorkspacePathQuery) {
    if let Some(attempt) = &q.attempt {
        access_log::note_attempt(attempt);
    }
    access_log::note_object(|| match q.path.as_deref() {
        None | Some("") => "/".to_string(),
        Some(path) => path.to_string(),
    });
}

/// Walk `segments` down from `root`, returning the [`scarab_storage::TreeTarget`]
/// they name (a sub-tree or a blob) plus whether the final entry is a symlink
/// (a blob whose content is the link target path, ADR-0061 s7 — `false` for the
/// root itself), or `NotFound` if any segment is missing.
async fn workspace_walk(
    cas: &Arc<dyn scarab_storage::Cas>,
    root: scarab_storage::TreeHash,
    segments: &[String],
) -> Result<(scarab_storage::TreeTarget, bool), ApiError> {
    use scarab_storage::TreeTarget;
    let mut cursor = TreeTarget::Tree(root);
    let mut symlink = false;
    for seg in segments {
        let tree = match cursor {
            TreeTarget::Tree(h) => h,
            // A path component descends into a file — no such directory. A
            // symlink is a blob too, so a path THROUGH one is refused rather
            // than resolved (the snapshot walk never follows links).
            TreeTarget::Blob(_) => return Err(ApiError::NotFound),
        };
        let entries = cas.tree_entries(&tree).await.map_err(browse_read_error)?;
        let entry = entries
            .into_iter()
            .find(|e| &e.name == seg)
            .ok_or(ApiError::NotFound)?;
        symlink = entry.is_symlink();
        cursor = entry.target;
    }
    Ok((cursor, symlink))
}

/// Read a step's output snapshot root hash, or `None` if it produced none.
/// With `attempt`, reads that attempt's immutable root (ADR-0056) instead of
/// the latest evidence. 410 when an admin has had the output deleted.
async fn step_snapshot_root(
    st: &AppState,
    run: &RunId,
    step: &StepId,
    attempt: Option<&str>,
) -> Result<Option<scarab_storage::TreeHash>, ApiError> {
    refuse_closed_output(st.db.as_ref(), run, step, attempt).await?;
    let root = match attempt {
        Some(a) => {
            st.db
                .attempt_output(run, step, &AttemptId(a.to_string()))
                .await?
        }
        None => st.db.step_output(run, step).await?,
    };
    Ok(root.map(scarab_storage::TreeHash))
}

/// 410 when an admin has had the output deleted that `attempt` of `step` stored, or
/// the one its latest evidence is from.
pub(crate) async fn refuse_closed_output(
    db: &dyn Db,
    run: &RunId,
    step: &StepId,
    attempt: Option<&str>,
) -> Result<(), ApiError> {
    let closed = ClosedFiles::of(db, run).await?;
    if closed.is_empty() {
        return Ok(());
    }
    let attempt = match attempt {
        Some(a) => Some(AttemptId(a.to_string())),
        None => db.step_evidence_attempt(run, step).await?,
    };
    closed.refuse(
        RunFileKind::Outputs,
        FilesRead::Attempt(step, attempt.as_ref()),
    )
}

/// List a directory of a step's workspace snapshot
///
/// List a directory inside a step's output workspace snapshot. The
/// live Pod workspace is gone once the step ends (`restartPolicy: Never`); what
/// survives is the content-addressed snapshot, walked read-only here. Read at
/// the run's tenant.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/workspace",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        ("path" = Option<String>, Query, description = "sub-path within the snapshot (default = root)"),
        ("attempt" = Option<String>, Query, description = "attempt id — that attempt's immutable snapshot instead of the latest")
    ),
    responses(
        (status = 200, body = WorkspaceListing),
        (status = 410, description = "an admin deleted these stored outputs before their retention ended"),
        (status = 404, description = "no such run/path or browse disabled"),
        (status = 503, description = "the workspace store could not be read now")
    )
)]
pub(crate) async fn list_workspace(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    Query(q): Query<WorkspacePathQuery>,
) -> Result<Json<WorkspaceListing>, ApiError> {
    use scarab_storage::TreeTarget;
    let run = RunId(id);
    note_path(&q);
    let scope = run_scope(st.db.as_ref(), &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    let cas = st.workspace_cas.as_ref().ok_or(ApiError::NotFound)?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    let path = q.path.unwrap_or_default();
    let segments = workspace_segments(&path)?;
    let root = match step_snapshot_root(&st, &run, &StepId(step), q.attempt.as_deref()).await? {
        Some(r) => r,
        // No snapshot yet — a running step, a gate, or a non-snapshotting
        // backend. Report unavailable rather than 404 so the UI can explain.
        None => {
            return Ok(Json(WorkspaceListing {
                path,
                available: false,
                entries: Vec::new(),
            }))
        }
    };
    let tree = match workspace_walk(cas, root, &segments).await?.0 {
        TreeTarget::Tree(h) => h,
        // The path names a file, not a directory.
        TreeTarget::Blob(_) => return Err(ApiError::NotFound),
    };
    let mut entries: Vec<WorkspaceEntryDto> = Vec::new();
    for e in cas.tree_entries(&tree).await.map_err(browse_read_error)? {
        // A symlink is a blob whose CONTENT is the link target path, marked by
        // the mode file-type bits (ADR-0061 s7, git-bug 1344d1d) — name it for
        // what the filesystem it represents held, never as a plain file. The
        // target blob is a path (tiny), so resolve it inline for the listing.
        let (kind, target) = match (&e.target, e.is_symlink()) {
            (TreeTarget::Tree(_), _) => ("dir", None),
            (TreeTarget::Blob(h), true) => {
                let target = cas
                    .get_blob(h)
                    .await
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b).into_owned());
                ("symlink", target)
            }
            (TreeTarget::Blob(_), false) => ("file", None),
        };
        entries.push(WorkspaceEntryDto {
            name: e.name,
            kind: kind.to_string(),
            target,
        });
    }
    // Directories first, then lexicographic — a conventional file listing
    // (symlinks group with files).
    entries.sort_by(|a, b| (a.kind != "dir", &a.name).cmp(&(b.kind != "dir", &b.name)));
    Ok(Json(WorkspaceListing {
        path,
        available: true,
        entries,
    }))
}

/// Read a file of a step's workspace snapshot
///
/// Stream one file's bytes from a step's output workspace snapshot.
/// Read at the run's tenant; immutable content.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/workspace/file",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        ("path" = String, Query, description = "file path within the snapshot"),
        ("attempt" = Option<String>, Query, description = "attempt id — that attempt's immutable snapshot instead of the latest")
    ),
    responses(
        (status = 200, description = "the file bytes. For a symlink the body is the link \
            TARGET PATH (that is all the snapshot stores for it), flagged by the \
            `X-Scarab-Symlink: 1` response header — it is never the target's content"),
        (status = 410, description = "an admin deleted these stored outputs before their retention ended"),
        (status = 404, description = "no such file or browse disabled"),
        (status = 429, description = "the caller has as many artifact and workspace file downloads in progress on this server as allowed; try again after `Retry-After`"),
        (status = 503, description = "the workspace store could not be read now, or this server is sending as many files as it allows (with `Retry-After`)")
    )
)]
pub(crate) async fn get_workspace_file(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    Query(q): Query<WorkspacePathQuery>,
) -> Result<Response, ApiError> {
    use scarab_storage::TreeTarget;
    let run = RunId(id);
    note_path(&q);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    // A download slot before any read; a streamed body holds it, a file
    // sent whole lets go of it on return (git-bug b2ce2d6).
    let slot = st.take_browse_download_slot(&caller.subject)?;
    let cas = st.workspace_cas.as_ref().ok_or(ApiError::NotFound)?;
    let path = q.path.unwrap_or_default();
    let segments = workspace_segments(&path)?;
    if segments.is_empty() {
        return Err(ApiError::NotFound);
    }
    let root = step_snapshot_root(&st, &run, &StepId(step), q.attempt.as_deref())
        .await?
        .ok_or(ApiError::NotFound)?;
    let (blob, symlink) = match workspace_walk(cas, root, &segments).await? {
        (TreeTarget::Blob(h), symlink) => (h, symlink),
        (TreeTarget::Tree(_), _) => return Err(ApiError::NotFound),
    };
    let mut read = cas.open_blob(&blob).await.map_err(browse_read_error)?;
    // Serve text inline where it looks like UTF-8 (logs, source, configs); fall
    // back to octet-stream so a binary triggers a download rather than mojibake.
    // The file streams, so only its first `SNIFF_BYTES` are looked at: a read
    // error before then still gets a status (404 or 503), as nothing has been
    // sent.
    let mut head = Vec::new();
    let mut ended = false;
    while head.len() < SNIFF_BYTES {
        match read.next_chunk().await.map_err(browse_read_error)? {
            Some(chunk) => head.extend_from_slice(&chunk),
            None => {
                ended = true;
                break;
            }
        }
    }
    let text = match std::str::from_utf8(&head) {
        Ok(_) => true,
        // A character cut at the end of the window is still text.
        Err(e) => !ended && e.error_len().is_none(),
    };
    let content_type = if text {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    };
    let mut resp = if ended {
        let len = head.len() as u64;
        let mut resp = Body::from(head).into_response();
        resp.headers_mut()
            .insert(axum::http::header::CONTENT_LENGTH, len.into());
        resp
    } else {
        streamed(slot, read.put_back(head))
    };
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static(content_type),
    );
    // The type is picked from the bytes above; a browser must not pick
    // another (HTML) from them.
    resp.headers_mut().insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        axum::http::HeaderValue::from_static("nosniff"),
    );
    // A symlink's blob is the link TARGET PATH, not the target's content
    // (ADR-0061 s7). Streaming it is honest — that IS everything the snapshot
    // stores for the entry — but only with the flag that says so, so a client
    // never presents a path as if it were file contents (git-bug 1344d1d).
    if symlink {
        resp.headers_mut().insert(
            axum::http::HeaderName::from_static("x-scarab-symlink"),
            axum::http::HeaderValue::from_static("1"),
        );
    }
    Ok(resp)
}
