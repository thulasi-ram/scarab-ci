//! A dispatch's file inputs (ADR 0096 §2, §3, §7): checking the Upload or
//! the earlier Run's file each input names, before the Run's first row;
//! then, once that row exists, claiming the Uploads, storing each file in
//! the Data Depot under the Run's own fences, one per place the Pipeline
//! puts it, and recording where it is.
//!
//! The order, and why:
//! 1. [`check`], before any row: the caller is a person for an Upload, and
//!    may read Runs for a reuse; each Upload is theirs, in this Project,
//!    unexpired, unclaimed and within the input's size, and its bytes match
//!    its record; each reused file is a Run's of this Project, still
//!    stored, within the input's size, and its bytes match the Run's
//!    record. A refusal leaves nothing.
//! 2. The Run's first row (the `run.create` decision or `persist`).
//! 3. [`CheckedFiles::store`]: the claim, a compare-and-set all or none;
//!    the copy into the Data Depot; one row per file and path.
//! 4. [`CheckedFiles::settle`]: a created Run deletes its staging objects;
//!    a Run whose creation failed, or that the creation sweep ended, gives
//!    its claims back.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use scarab_engine::ports::{Claim, RunFileRoot, Upload, UploadOwner};
use scarab_engine::{Db, DbError, FilesRead, RunFileKind, RunId, Timestamp};
use scarab_pipeline::{ParamSpec, PipelineIr, FILE_INPUT_HINT};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::base::closed_files::said;
use crate::depot::run_files::{read_run_file, ReadFailed, RunFileDepot};
use crate::launch::origin::TriggerError;

/// How long storing every file of one dispatch may take, all places
/// together; each store is bounded by 30 seconds on its own. Well inside
/// the bound on an unfinished creation, and a dispatch holds an upload
/// slot for all of it.
const STORE_ALL_BUDGET: Duration = Duration::from_secs(120);

/// Where a Run's file inputs are read from and stored: the object store the
/// Upload endpoint staged them in, the Data Depot, and the store a Run's
/// stored file is read back from. The first two are needed for any file:
/// a server with either missing refuses a dispatch that names a file. The
/// reader is needed only to reuse a Run's file.
#[derive(Clone, Copy)]
pub struct FileStorage<'a> {
    staging: &'a dyn scarab_storage::ObjectStore,
    depot: &'a RunFileDepot,
    reader: Option<&'a dyn scarab_storage::Cas>,
    /// The server's cap on one file, in bytes: an input with no `max_size`
    /// takes at most this, and one with a larger `max_size` too.
    max_bytes: u64,
}

impl<'a> FileStorage<'a> {
    /// Files staged in `staging`, stored through `depot`, read back through
    /// `reader`, each at most `max_bytes`.
    pub(crate) fn new(
        staging: &'a dyn scarab_storage::ObjectStore,
        depot: &'a RunFileDepot,
        reader: Option<&'a dyn scarab_storage::Cas>,
        max_bytes: u64,
    ) -> Self {
        Self {
            staging,
            depot,
            reader,
            max_bytes,
        }
    }

    /// The input `spec`'s limit: its `max_size`, capped by the server's.
    fn cap(&self, spec: &ParamSpec) -> u64 {
        spec.max_size
            .map_or(self.max_bytes, |m| m.min(self.max_bytes))
    }

    /// The Upload's staged bytes, read back and checked against its row.
    async fn read_staged(&self, upload: &Upload) -> Result<Vec<u8>, Staged> {
        let bytes = match self.staging.get(&upload.object_key).await {
            Ok(bytes) => bytes,
            Err(scarab_storage::StorageError::NotFound) => return Err(Staged::Mismatch),
            Err(e) => {
                tracing::warn!(upload = %upload.id, error = %e, "run file: could not read a staged upload");
                return Err(Staged::Unread);
            }
        };
        if bytes.len() as u64 != upload.size
            || format!("{:x}", Sha256::digest(&bytes)) != upload.sha256
        {
            return Err(Staged::Mismatch);
        }
        Ok(bytes)
    }

    /// Delete the Upload's staged object, once a Run holds its file. Best
    /// effort: a delete that fails is logged, and the bucket's lifecycle
    /// rule removes the object.
    async fn discard_staged(&self, upload: &Upload) {
        if let Err(err) = self.staging.delete(&upload.object_key).await {
            tracing::warn!(key = %upload.object_key, error = %err, "run file: could not delete a staged upload");
        }
    }

    /// The reused file's bytes, read from the source Run's root and checked
    /// against its record.
    async fn read_reused(&self, r: &Reused) -> Result<Vec<u8>, Reread> {
        let Some(reader) = self.reader else {
            return Err(Reread::NoReader);
        };
        let root = scarab_storage::TreeHash(r.root.clone());
        let bytes = match read_run_file(reader, root, &r.path).await {
            Ok(bytes) => bytes,
            Err(ReadFailed::Expired | ReadFailed::NoEntry) => return Err(Reread::Gone),
            Err(ReadFailed::Store(e)) => {
                tracing::warn!(run = %r.run.0, error = %e, "run file: could not read a Run's file to reuse");
                return Err(Reread::Unread);
            }
        };
        if !r.pinned.matches(&bytes) {
            return Err(Reread::Mismatch);
        }
        Ok(bytes)
    }

    /// Store `bytes` as file input `param`'s file at `path` for `run`, under
    /// the Run's fence for it ([`RunFileDepot::store`]); the tree root.
    async fn store(
        &self,
        run: &RunId,
        param: &str,
        path: &str,
        bytes: &[u8],
    ) -> Result<scarab_storage::TreeHash, scarab_storage::StorageError> {
        self.depot.store(&run.0, param, path, bytes).await
    }
}

/// Who names the files in a dispatch, from the request's caller.
#[derive(Debug, Clone)]
pub struct Claimant {
    /// The person's Principal id: an Upload is theirs when they sent it.
    pub subject: String,
    /// Whether this caller may put an Upload into a Run: a person, never an
    /// app acting for one (an OAuth token or a Plugin). An app may reuse a
    /// Run's file only from a Run of the same Pipeline file, for the same
    /// input.
    pub may_claim: bool,
    /// Whether this caller may read Runs: false for a token whose operation
    /// list does not name `run.read`. Reusing a Run's file reads that Run.
    pub may_read_runs: bool,
}

/// The facts of a dispatch that [`check`] reads: the repository, the
/// Pipeline file and its IR, the supplied values, and the time.
pub(crate) struct FileDispatch<'a> {
    repo: &'a scarab_forge::RepoRef,
    pipeline_path: &'a str,
    ir: &'a PipelineIr,
    supplied: &'a BTreeMap<String, serde_json::Value>,
    now: Timestamp,
}

impl<'a> FileDispatch<'a> {
    /// A dispatch of the Pipeline at `pipeline_path` in `repo`, compiled to
    /// `ir`, with the `supplied` values, at `now`.
    pub(crate) fn new(
        repo: &'a scarab_forge::RepoRef,
        pipeline_path: &'a str,
        ir: &'a PipelineIr,
        supplied: &'a BTreeMap<String, serde_json::Value>,
        now: Timestamp,
    ) -> Self {
        Self {
            repo,
            pipeline_path,
            ir,
            supplied,
            now,
        }
    }
}

/// A file input's value naming an Upload.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadRequest {
    upload: String,
}

/// A file input's value naming an earlier Run's file: the Run, and its
/// file input.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FromRunRequest {
    from_run: String,
    param: String,
}

/// What a file input's value in a dispatch names. Never a digest and never
/// a path: the Upload's row, or the earlier Run's, says what the file is,
/// and the Pipeline says where it goes.
enum FileRequest {
    Upload(String),
    FromRun { run: RunId, param: String },
}

/// The value a Run stores for a file input (`runs.params`): what the file
/// is. Written only by the server: a request never supplies it. Its path
/// is the Pipeline's, and who sent it is on the Upload.
#[derive(Serialize, Deserialize)]
pub(crate) struct PinnedFile {
    filename: String,
    size: u64,
    sha256: String,
    /// The Run whose file this reuses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from_run: Option<String>,
}

impl PinnedFile {
    /// The stored value of file input `name` in a Run's `params`; `None`
    /// when it has none or the value is not a file's.
    pub(crate) fn of(params: &BTreeMap<String, serde_json::Value>, name: &str) -> Option<Self> {
        serde_json::from_value(params.get(name)?.clone()).ok()
    }

    /// The name the uploader gave the file. Untrusted text.
    pub(crate) fn filename(&self) -> &str {
        &self.filename
    }

    /// Its size in bytes.
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// Its sha256, lowercase hex.
    pub(crate) fn sha256(&self) -> &str {
        &self.sha256
    }

    /// Whether `bytes` are this file: its size and its sha256.
    pub(crate) fn matches(&self, bytes: &[u8]) -> bool {
        bytes.len() as u64 == self.size && format!("{:x}", Sha256::digest(bytes)) == self.sha256
    }
}

/// Why [`check`] refused a dispatch. Nothing of a Run exists yet.
#[derive(Debug, thiserror::Error)]
pub enum FileRefusal {
    /// A file input's value, Upload or reused file is not one the Run can
    /// take (400). On its own line, so a client can tell which input.
    #[error("invalid launch parameters:\n  - {0}")]
    Invalid(String),
    /// An app named an Upload (403).
    #[error("an app cannot put an Upload into a Run; an agent can only reuse a Run's file")]
    App,
    /// A caller reused a file it may not (403): a token that may not read
    /// Runs, or an app reusing another Pipeline's file or another input's.
    #[error("{0}")]
    AgentReuse(String),
    /// The Upload is already another Run's (409). Only its uploader gets
    /// this far.
    #[error("upload `{upload}` is already used by Run `{run}`")]
    Claimed { upload: String, run: String },
    /// An admin has had the reused file deleted (410).
    #[error("{0}")]
    Deleted(String),
    /// The server cannot store or read a file (503).
    #[error("{0}")]
    Unavailable(String),
    #[error(transparent)]
    Db(DbError),
}

/// The file an earlier Run took, checked for reuse: what it is, where the
/// source Run stored it, and where it came from first.
struct Reused {
    run: RunId,
    /// `Run #<N>`, else `` Run `<id>` ``.
    label: String,
    root: String,
    path: String,
    /// The original Upload, copied forward.
    upload_id: Option<String>,
    /// Who uploaded it first.
    uploader: String,
    /// What the source Run records the file is.
    pinned: PinnedFile,
}

/// Where a checked file's bytes come from.
enum Source {
    Upload(Upload),
    Reused(Reused),
}

/// One file input, checked: where its bytes come from, and every path the
/// Run stores it at. Its bytes are read again when the file is stored, not
/// held from the check (a dispatch holds one file in memory at a time).
struct CheckedFile {
    param: String,
    /// The path the Pipeline's interface declares.
    declared_path: String,
    /// Every path a Step receives the file at, the declared one included,
    /// in order.
    paths: Vec<String>,
    source: Source,
}

impl CheckedFile {
    fn filename(&self) -> &str {
        match &self.source {
            Source::Upload(u) => &u.filename,
            Source::Reused(r) => r.pinned.filename(),
        }
    }
    fn size(&self) -> u64 {
        match &self.source {
            Source::Upload(u) => u.size,
            Source::Reused(r) => r.pinned.size(),
        }
    }
    fn sha256(&self) -> &str {
        match &self.source {
            Source::Upload(u) => &u.sha256,
            Source::Reused(r) => r.pinned.sha256(),
        }
    }
}

/// The file inputs of a dispatch, checked before the Run's first row
/// ([`check`]), with the ports that store them.
pub struct CheckedFiles<'a> {
    storage: FileStorage<'a>,
    owner: UploadOwner,
    entries: Vec<CheckedFile>,
}

/// The one answer for an Upload the caller may not use here: missing, sent
/// by someone else, for another org or Project, or expired. It says the
/// same for each, so it tells nobody whether another person's id exists.
fn not_yours(id: &str) -> FileRefusal {
    FileRefusal::Invalid(format!(
        "upload `{id}`: no unexpired Upload of yours in this Project"
    ))
}

/// The one answer for a Run's file the dispatch may not reuse: the Run is
/// missing or in another Project, or has no stored file `param`. It says
/// the same for each, so it tells nothing about other Projects.
fn not_reusable(name: &str, run: &RunId, param: &str) -> FileRefusal {
    FileRefusal::Invalid(format!(
        "`{name}`: Run `{}` has no file `{param}` in this Project that this Run can reuse",
        run.0
    ))
}

/// How a refusal names a source Run: by its number, else its id.
fn run_label(run: &RunId, number: Option<i64>) -> String {
    match number {
        Some(n) => format!("Run #{n}"),
        None => format!("Run `{}`", run.0),
    }
}

/// Check the file inputs `d.ir` declares against the supplied values,
/// before the Run's first row: `None` when it declares none. For each:
/// - the value is `{"upload": "<id>"}`, and no id is named twice, or
///   `{"from_run": "<run id>", "param": "<input>"}`;
/// - for an Upload, the caller is a person (`claimant`); for a reuse, it
///   may read Runs; and the server can store a file (`storage`);
/// - an Upload was sent by the caller, for `d.repo`'s org and Project
///   (compared as the registry spells them), and has not expired; else one
///   400 for all of these, which is not an oracle for others' ids; no Run
///   claimed it (409, naming the Run); it fits the input's `max_size` and
///   the server's cap; its staged bytes are there and match its size and
///   sha256;
/// - a reused file is a Run's of this Project with a stored file `param`
///   (else one 400 for all of these); an app reuses only from a Run of the
///   same Pipeline file, for the same input (403); it fits the input; its
///   bytes are still stored (else 400, expired; 503 when the store does
///   not answer) and match the source Run's record.
///
/// The store reads each file again and checks it again
/// ([`CheckedFiles::store`]).
pub(crate) async fn check<'a>(
    db: &dyn Db,
    storage: Option<FileStorage<'a>>,
    connections: Option<&dyn scarab_forge::ForgeConnectionStore>,
    claimant: Option<&Claimant>,
    d: FileDispatch<'_>,
) -> Result<Option<CheckedFiles<'a>>, FileRefusal> {
    let declared: Vec<&ParamSpec> =
        d.ir.interface
            .inputs
            .iter()
            .filter(|p| p.is_workspace_file())
            .collect();
    if declared.is_empty() {
        return Ok(None);
    }
    let mut named: Vec<(&ParamSpec, FileRequest)> = Vec::new();
    let mut seen = BTreeSet::new();
    for spec in declared.iter().copied() {
        let request = requested_file(&spec.name, d.supplied.get(&spec.name))?;
        if let FileRequest::Upload(id) = &request {
            if !seen.insert(id.clone()) {
                return Err(FileRefusal::Invalid(format!(
                    "upload `{id}` is named by more than one file input; each file input takes \
                     its own Upload"
                )));
            }
        }
        named.push((spec, request));
    }
    let Some(claimant) = claimant else {
        return Err(FileRefusal::Invalid(format!(
            "`{}`: only a person's dispatch can give a Run a file",
            declared[0].name
        )));
    };
    for (spec, request) in &named {
        match request {
            FileRequest::Upload(_) if !claimant.may_claim => return Err(FileRefusal::App),
            FileRequest::FromRun { .. } if !claimant.may_read_runs => {
                return Err(FileRefusal::AgentReuse(format!(
                    "`{}`: this token or Plugin call may not read Runs (`run.read`), so it \
                     cannot reuse a Run's file",
                    spec.name
                )))
            }
            _ => {}
        }
    }
    let Some(storage) = storage else {
        return Err(FileRefusal::Unavailable(
            "this server has no object storage or no Data Depot, so a Run cannot take a file"
                .into(),
        ));
    };
    let owner = run_owner(connections, d.repo, &claimant.subject).await?;
    let placements = d.ir.file_placements();

    let mut entries = Vec::with_capacity(named.len());
    for (spec, request) in named {
        let source = match request {
            FileRequest::Upload(id) => Source::Upload(
                checked_upload(db, storage, connections, &owner, spec, id, d.now).await?,
            ),
            FileRequest::FromRun { run, param } => {
                let ctx = ReuseContext {
                    db,
                    storage,
                    connections,
                    owner: &owner,
                    claimant,
                    pipeline_path: d.pipeline_path,
                };
                Source::Reused(ctx.check(spec, run, param).await?)
            }
        };
        let declared_path = scarab_pipeline::file_input_text(spec)
            .ok_or_else(|| {
                FileRefusal::Invalid(format!(
                    "`{}`: the file input declares no `path:`",
                    spec.name
                ))
            })?
            .to_string();
        let mut paths: BTreeSet<String> = placements
            .iter()
            .filter(|p| p.input() == spec.name)
            .map(|p| p.path().to_string())
            .collect();
        paths.insert(declared_path.clone());
        entries.push(CheckedFile {
            param: spec.name.clone(),
            declared_path,
            paths: paths.into_iter().collect(),
            source,
        });
    }
    Ok(Some(CheckedFiles {
        storage,
        owner,
        entries,
    }))
}

/// The Upload `id` for input `spec`, checked as [`check`] says.
async fn checked_upload(
    db: &dyn Db,
    storage: FileStorage<'_>,
    connections: Option<&dyn scarab_forge::ForgeConnectionStore>,
    owner: &UploadOwner,
    spec: &ParamSpec,
    id: String,
    now: Timestamp,
) -> Result<Upload, FileRefusal> {
    let upload = db
        .upload(&id)
        .await
        .map_err(FileRefusal::Db)?
        .ok_or_else(|| not_yours(&id))?;
    if !owned_by(&upload, connections, owner, now).await? {
        return Err(not_yours(&id));
    }
    if let Some(run) = &upload.claimed_by_run {
        return Err(FileRefusal::Claimed {
            upload: id,
            run: run.0.clone(),
        });
    }
    let cap = storage.cap(spec);
    if upload.size > cap {
        return Err(FileRefusal::Invalid(format!(
            "`{}`: upload `{id}` is {} bytes, more than the {cap} this input takes",
            spec.name, upload.size
        )));
    }
    match storage.read_staged(&upload).await {
        Ok(_) => Ok(upload),
        Err(Staged::Mismatch) => Err(FileRefusal::Invalid(format!(
            "upload `{id}`: the uploaded file does not match its record; upload it again"
        ))),
        Err(Staged::Unread) => Err(FileRefusal::Unavailable(format!(
            "could not read upload `{id}` from object storage"
        ))),
    }
}

/// What checking a reused file reads.
struct ReuseContext<'c, 'a> {
    db: &'c dyn Db,
    storage: FileStorage<'a>,
    connections: Option<&'c dyn scarab_forge::ForgeConnectionStore>,
    owner: &'c UploadOwner,
    claimant: &'c Claimant,
    pipeline_path: &'c str,
}

impl ReuseContext<'_, '_> {
    /// Run `run`'s file `param`, for input `spec`, checked as [`check`]
    /// says. The tenant check comes first: an app's refusal names the
    /// source Run's Pipeline file, which only a Run of this Project may
    /// tell.
    async fn check(
        &self,
        spec: &ParamSpec,
        run: RunId,
        param: String,
    ) -> Result<Reused, FileRefusal> {
        let name = spec.name.as_str();
        let db = self.db;
        // The caller passed Write on this Project, and a Run's read check is
        // its Project's scope: a Run of this Project is one the caller may
        // read. A token that may not read Runs was refused before.
        if !self.in_owners_project(&run).await? {
            return Err(not_reusable(name, &run, &param));
        }
        // A Run still being created, or whose creation failed, wrote its
        // file rows before its own and may never start: its file is not
        // reused (flow audit 0.24.0 L4).
        if db
            .run_creation_unfinished(&run)
            .await
            .map_err(FileRefusal::Db)?
        {
            return Err(not_reusable(name, &run, &param));
        }
        let number = db.run_number(&run).await.map_err(FileRefusal::Db)?;
        let label = run_label(&run, number);
        if !self.claimant.may_claim {
            let source = db
                .run_pipeline_source(&run)
                .await
                .map_err(FileRefusal::Db)?
                .map(|s| s.path);
            if source.as_deref() != Some(self.pipeline_path) {
                return Err(FileRefusal::AgentReuse(format!(
                    "`{name}`: an agent may reuse a file only from a Run of this pipeline \
                     (`{}`); {label} ran `{}`",
                    self.pipeline_path,
                    source.as_deref().unwrap_or("<unknown>")
                )));
            }
            if param != spec.name {
                return Err(FileRefusal::AgentReuse(format!(
                    "`{name}`: an agent may reuse only the file of the same input; `param` is \
                     `{param}`"
                )));
            }
        }
        let params = db.run_params(&run).await.map_err(FileRefusal::Db)?;
        let Some(stored) = PinnedFile::of(&params, &param) else {
            return Err(not_reusable(name, &run, &param));
        };
        if let Some(why) = deleted_by_an_admin(db, &run)
            .await
            .map_err(FileRefusal::Db)?
        {
            return Err(FileRefusal::Deleted(format!("`{name}`: {why}")));
        }
        // Every row of one input holds the same bytes: the first will do.
        let Some(row) = db
            .run_file_roots(&run)
            .await
            .map_err(FileRefusal::Db)?
            .into_iter()
            .find(|r| r.param == param)
        else {
            return Err(not_reusable(name, &run, &param));
        };
        // A claimed Upload row is never deleted: a source with none is a Run
        // whose creation failed after its copy and whose claim was released
        // and swept, and its file is not reused.
        let uploader = match &row.upload_id {
            Some(id) => db
                .upload(id)
                .await
                .map_err(FileRefusal::Db)?
                .map(|u| u.uploader),
            None => None,
        };
        let Some(uploader) = uploader.filter(|u| !u.is_empty()) else {
            return Err(not_reusable(name, &run, &param));
        };
        let cap = self.storage.cap(spec);
        if stored.size() > cap {
            return Err(FileRefusal::Invalid(format!(
                "`{name}`: the file of {label} is {} bytes, more than the {cap} this input takes",
                stored.size()
            )));
        }
        let reused = Reused {
            run,
            label,
            root: row.root,
            path: row.path,
            upload_id: row.upload_id,
            uploader,
            pinned: stored,
        };
        match self.storage.read_reused(&reused).await {
            Ok(_) => Ok(reused),
            Err(Reread::NoReader) => Err(FileRefusal::Unavailable(
                "this server has no Data Depot to read a Run's file from".into(),
            )),
            Err(Reread::Gone) => Err(FileRefusal::Invalid(format!(
                "`{name}`: the file of {} has expired; upload the file again",
                reused.label
            ))),
            Err(Reread::Mismatch) => Err(FileRefusal::Invalid(format!(
                "`{name}`: the file of {} does not match its record; upload the file again",
                reused.label
            ))),
            Err(Reread::Unread) => Err(FileRefusal::Unavailable(format!(
                "could not read the file of {} now; try again later",
                reused.label
            ))),
        }
    }

    /// Whether `run` belongs to the dispatch's org and Project: the org as
    /// the registry spells it on both sides, the Project by its name key.
    async fn in_owners_project(&self, run: &RunId) -> Result<bool, FileRefusal> {
        let Some((org, project)) = self.db.run_tenant(run).await.map_err(FileRefusal::Db)? else {
            return Ok(false);
        };
        if scarab_forge::project_name_key(&project)
            != scarab_forge::project_name_key(&self.owner.project)
        {
            return Ok(false);
        }
        Ok(canonical_org(self.connections, &org).await? == self.owner.org)
    }
}

/// Why no Run may take a file of `run` any more, when an admin has had its uploaded
/// files deleted. The Depot can still have the bytes.
async fn deleted_by_an_admin(db: &dyn Db, run: &RunId) -> Result<Option<String>, DbError> {
    let kind = RunFileKind::UploadedFiles;
    let deletions = db.run_file_deletions(run).await?;
    let closing = deletions
        .iter()
        .find(|d| d.closes(kind, FilesRead::OfTheRun));
    Ok(closing.map(|d| said(d, kind)))
}

/// Why a reused file's bytes cannot be used.
enum Reread {
    /// The tree or the blob is gone, or the path holds no file.
    Gone,
    /// Another size or sha256 than the source Run records.
    Mismatch,
    /// The store did not answer (logged).
    Unread,
    /// This server has no store to read a Run's file from.
    NoReader,
}

/// What a file input's supplied value names. A text value never reaches
/// here (`resolve_params` refused it); this is the server's check of the
/// object's shape.
fn requested_file(name: &str, raw: Option<&serde_json::Value>) -> Result<FileRequest, FileRefusal> {
    let Some(raw) = raw else {
        return Err(FileRefusal::Invalid(format!(
            "`{name}`: required parameter not supplied"
        )));
    };
    if let Ok(r) = serde_json::from_value::<UploadRequest>(raw.clone()) {
        return Ok(FileRequest::Upload(r.upload));
    }
    if let Ok(r) = serde_json::from_value::<FromRunRequest>(raw.clone()) {
        return Ok(FileRequest::FromRun {
            run: RunId(r.from_run),
            param: r.param,
        });
    }
    Err(FileRefusal::Invalid(format!(
        "`{name}`: a file input takes `{{\"upload\": \"<id>\"}}` or \
         `{{\"from_run\": \"<run id>\", \"param\": \"<input>\"}}`: {FILE_INPUT_HINT}"
    )))
}

/// Whose Uploads the Run may claim: the caller's, for `repo`'s org and
/// Project as the registry spells them. Without a registry, as typed.
async fn run_owner(
    connections: Option<&dyn scarab_forge::ForgeConnectionStore>,
    repo: &scarab_forge::RepoRef,
    subject: &str,
) -> Result<UploadOwner, FileRefusal> {
    let org = canonical_org(connections, &repo.owner).await?;
    let project = match connections {
        Some(c) => c
            .project_named(&org, &repo.name)
            .await
            .map_err(registry_err)?
            .unwrap_or_else(|| repo.name.clone()),
        None => repo.name.clone(),
    };
    Ok(UploadOwner {
        uploader: subject.to_string(),
        org,
        project,
    })
}

/// Whether `upload` is `owner`'s to claim now: sent by them, for their org
/// and Project (the row's org as typed at upload, compared canonically),
/// and not expired.
async fn owned_by(
    upload: &Upload,
    connections: Option<&dyn scarab_forge::ForgeConnectionStore>,
    owner: &UploadOwner,
    now: Timestamp,
) -> Result<bool, FileRefusal> {
    if upload.uploader != owner.uploader || upload.expires_at.0 <= now.0 {
        return Ok(false);
    }
    if upload.project != owner.project {
        return Ok(false);
    }
    Ok(canonical_org(connections, &upload.org).await? == owner.org)
}

/// The org `typed` names, as the registry spells it
/// ([`crate::base::orgs::canonical_org`]).
async fn canonical_org(
    connections: Option<&dyn scarab_forge::ForgeConnectionStore>,
    typed: &str,
) -> Result<String, FileRefusal> {
    let Some(connections) = connections else {
        return Ok(typed.to_string());
    };
    let known = connections.list_orgs().await.map_err(registry_err)?;
    Ok(crate::base::orgs::canonical_org(&known, typed))
}

fn registry_err(e: impl std::fmt::Display) -> FileRefusal {
    FileRefusal::Db(DbError::Other(format!("forge registry: {e}")))
}

/// Why an Upload's staged bytes cannot be used.
enum Staged {
    /// Missing, or another size or sha256 than its row records.
    Mismatch,
    /// Object storage did not answer (logged).
    Unread,
}

/// The error that fails a Run whose file could not be stored, after its
/// first row: the Run ends Failed with this as its reason.
fn not_stored(run: &RunId, why: String, claim_lost: bool) -> TriggerError {
    TriggerError::FileNotStored {
        run: run.clone(),
        why,
        claim_lost,
    }
}

impl CheckedFiles<'_> {
    /// What the `run.create` Policies read of the files (`file_inputs`).
    /// A reused file names the Run it comes from and its first uploader.
    pub(crate) fn policy_facts(&self) -> Vec<scarab_policy::run_create::FileInput> {
        self.entries
            .iter()
            .map(|e| {
                let (uploader, from_run) = match &e.source {
                    Source::Upload(u) => (u.uploader.clone(), None),
                    Source::Reused(r) => (r.uploader.clone(), Some(r.run.0.clone())),
                };
                scarab_policy::run_create::FileInput {
                    name: e.param.clone(),
                    path: e.declared_path.clone(),
                    filename: scarab_policy::schema::FreeText(e.filename().to_string()),
                    size: e.size(),
                    sha256: e.sha256().to_string(),
                    uploader,
                    from_run,
                }
            })
            .collect()
    }

    /// `text` (the resolved params, each file input its path) as the Run
    /// stores them: each file input pinned to what the file is
    /// ([`PinnedFile`]), and a reused one to the Run it came from.
    pub(crate) fn stored_params(
        &self,
        text: &BTreeMap<String, serde_json::Value>,
    ) -> BTreeMap<String, serde_json::Value> {
        let mut stored = text.clone();
        for e in &self.entries {
            let pinned = PinnedFile {
                filename: e.filename().to_string(),
                size: e.size(),
                sha256: e.sha256().to_string(),
                from_run: match &e.source {
                    Source::Upload(_) => None,
                    Source::Reused(r) => Some(r.run.0.clone()),
                },
            };
            stored.insert(
                e.param.clone(),
                serde_json::to_value(pinned).unwrap_or(serde_json::Value::Null),
            );
        }
        stored
    }

    /// Once the Run's first row exists: claim every Upload, all or none,
    /// store each file in the Data Depot under the Run's fence for each
    /// path it lands at, and record the roots. A reused file is read again
    /// and checked again; its Upload is the source Run's, never claimed.
    /// All the stores together are bounded by 120 seconds. Any failure is
    /// [`TriggerError::FileNotStored`], which ends the Run Failed;
    /// [`settle`](Self::settle) then gives the claims back.
    pub(crate) async fn store(
        &self,
        db: &dyn Db,
        run: &RunId,
        now: Timestamp,
    ) -> Result<(), TriggerError> {
        let ids: Vec<String> = self
            .entries
            .iter()
            .filter_map(|e| match &e.source {
                Source::Upload(u) => Some(u.id.clone()),
                Source::Reused(_) => None,
            })
            .collect();
        if let Claim::Lost = db.claim_uploads(&ids, run, &self.owner, now).await? {
            return Err(not_stored(
                run,
                format!(
                    "could not claim upload `{}`: another Run took it, it expired, or this Run's \
                     creation ended",
                    ids.join("`, `")
                ),
                true,
            ));
        }
        let rows = match tokio::time::timeout(STORE_ALL_BUDGET, self.store_all(db, run)).await {
            Ok(rows) => rows?,
            Err(_) => {
                return Err(not_stored(
                    run,
                    format!(
                        "the Data Depot did not store the files within {} seconds",
                        STORE_ALL_BUDGET.as_secs()
                    ),
                    false,
                ))
            }
        };
        db.insert_run_file_roots(run, &rows, now).await?;
        Ok(())
    }

    /// Read each file once and store it at each of its paths: the rows to
    /// record.
    async fn store_all(&self, db: &dyn Db, run: &RunId) -> Result<Vec<RunFileRoot>, TriggerError> {
        let mut rows = Vec::new();
        for e in &self.entries {
            // Asked again: the check was before the Run's first row.
            if let Source::Reused(r) = &e.source {
                if let Some(why) = deleted_by_an_admin(db, &r.run).await? {
                    return Err(not_stored(run, format!("`{}`: {why}", e.param), false));
                }
            }
            let bytes = self.bytes_of(e, run).await?;
            let (upload_id, from_run) = match &e.source {
                Source::Upload(u) => (Some(u.id.clone()), None),
                Source::Reused(r) => (r.upload_id.clone(), Some(r.run.clone())),
            };
            for path in &e.paths {
                let root = self
                    .storage
                    .store(run, &e.param, path, &bytes)
                    .await
                    .map_err(|err| {
                        // The error names the Depot's address: logged, never
                        // in the answer or the Run's reason.
                        tracing::warn!(run = %run.0, param = %e.param, %path, error = %err, "run file: the Data Depot did not store the file");
                        not_stored(run, "the Data Depot did not store the file".into(), false)
                    })?;
                rows.push(RunFileRoot {
                    param: e.param.clone(),
                    path: path.clone(),
                    root: root.0,
                    upload_id: upload_id.clone(),
                    from_run: from_run.clone(),
                });
            }
        }
        Ok(rows)
    }

    /// The file's bytes, read again and checked against its record.
    async fn bytes_of(&self, e: &CheckedFile, run: &RunId) -> Result<Vec<u8>, TriggerError> {
        match &e.source {
            Source::Upload(u) => {
                let id = &u.id;
                self.storage.read_staged(u).await.map_err(|why| {
                    let why = match why {
                        Staged::Mismatch => format!("upload `{id}` no longer matches its record"),
                        Staged::Unread => {
                            format!("could not read upload `{id}` from object storage")
                        }
                    };
                    not_stored(run, why, false)
                })
            }
            Source::Reused(r) => self.storage.read_reused(r).await.map_err(|_| {
                not_stored(
                    run,
                    format!("could not read the file of {}", r.label),
                    false,
                )
            }),
        }
    }

    /// After the Run's creation ended: a created Run's staging objects are
    /// deleted (the claimed rows stay; the bucket's lifecycle rule covers a
    /// delete that fails); any other end gives the claims back, a
    /// compare-and-set on `run`, so a claim this Run lost releases nothing
    /// of the Run that won it. Best effort: the uploads sweep releases a
    /// claim of a creation that ended, and the lifecycle rule removes a
    /// staging object left behind. A reused file has no staging object.
    pub(crate) async fn settle(&self, db: &dyn Db, run: &RunId, created: bool) {
        if !created {
            if let Err(e) = db.release_upload_claims(run).await {
                tracing::warn!(run = %run.0, error = %e, "run file: could not release the Run's upload claims; the sweep will");
            }
            return;
        }
        for e in &self.entries {
            let Source::Upload(u) = &e.source else {
                continue;
            };
            self.storage.discard_staged(u).await;
        }
    }
}

/// One message per file input of `ir` for a Run started without its files
/// (`given` false; ADR 0096 §3). A cron tick, a webhook or an upstream Run
/// has no file to give; the compiler keeps such triggers off a Pipeline with
/// a file input, and this holds whatever stored or future path reaches
/// admission.
pub(super) fn not_given(ir: &PipelineIr, given: bool) -> Vec<String> {
    if given {
        return Vec::new();
    }
    let inputs = ir.interface.inputs.iter();
    inputs
        .filter(|p| p.is_workspace_file())
        .map(|p| {
            format!(
                "`{}` is a file input: a Run of this Pipeline takes its file only from a \
                 dispatch that names an Upload",
                p.name
            )
        })
        .collect()
}

#[cfg(test)]
mod file_input_tests {
    use super::not_given;

    /// Kills: a Run of a Pipeline with a file input admitted with no file
    /// (a cron or webhook path), and a refusal of a Pipeline with none.
    #[test]
    fn a_file_input_without_its_file_is_refused() {
        let with = scarab_pipeline::compile_yaml(
            "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: notes, type: file, path: notes/release.md }\nsteps: [{ id: a, image: busybox }]\n",
        )
        .unwrap();
        let messages = not_given(&with, false);
        assert_eq!(messages.len(), 1);
        assert!(
            messages[0].starts_with("`notes` is a file input"),
            "{messages:?}"
        );
        assert!(not_given(&with, true).is_empty());

        let without = scarab_pipeline::compile_yaml("steps: [{ id: a, image: busybox }]").unwrap();
        assert!(not_given(&without, false).is_empty());
    }
}
