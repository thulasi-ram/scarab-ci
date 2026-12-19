//! A dispatch's file inputs (ADR 0096 §2, §3): checking the Uploads a
//! dispatch names before the Run's first row, then, once that row exists,
//! claiming them, storing each file in the Data Depot under the Run's own
//! fence, and recording where it is.
//!
//! The order, and why:
//! 1. [`check`], before any row: the caller is a person, each Upload is
//!    theirs, in this Project, unexpired, unclaimed and within the input's
//!    size, and its bytes match its record. A refusal leaves nothing.
//! 2. The Run's first row (the `run.create` decision or `persist`).
//! 3. [`CheckedFiles::store`]: the claim, a compare-and-set all or none;
//!    the copy into the Data Depot; one row per file.
//! 4. [`CheckedFiles::settle`]: a created Run deletes its staging objects;
//!    a Run whose creation failed, or that the creation sweep ended, gives
//!    its claims back.

use std::collections::{BTreeMap, BTreeSet};

use scarab_engine::ports::{Claim, RunFileRoot, Upload, UploadOwner};
use scarab_engine::{Db, DbError, RunId, Timestamp};
use scarab_pipeline::{Interface, ParamType, FILE_INPUT_HINT};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::depot::run_files::RunFileDepot;
use crate::launch::origin::TriggerError;

/// Where a Run's file inputs are read from and stored: the object store the
/// Upload endpoint staged them in, and the Data Depot. Both are needed: a
/// server with either missing refuses a dispatch that names an Upload.
#[derive(Clone, Copy)]
pub struct FileStorage<'a> {
    staging: &'a dyn scarab_storage::ObjectStore,
    depot: &'a RunFileDepot,
    /// The server's cap on one file, in bytes: an input with no `max_size`
    /// takes at most this, and one with a larger `max_size` too.
    max_bytes: u64,
}

impl<'a> FileStorage<'a> {
    /// Files staged in `staging`, stored through `depot`, each at most
    /// `max_bytes`.
    pub(crate) fn new(
        staging: &'a dyn scarab_storage::ObjectStore,
        depot: &'a RunFileDepot,
        max_bytes: u64,
    ) -> Self {
        Self {
            staging,
            depot,
            max_bytes,
        }
    }
}

/// Who names the Uploads in a dispatch, from the request's caller.
#[derive(Debug, Clone)]
pub struct Claimant {
    /// The person's Principal id: an Upload is theirs when they sent it.
    pub subject: String,
    /// Whether this caller may put an Upload into a Run: a person, never an
    /// app acting for one (an OAuth token or a Plugin).
    pub may_claim: bool,
}

/// What a file input's value in a dispatch is: the Upload it names. Never a
/// digest and never a path: the Upload's row says what the file is, and the
/// Pipeline says where it goes.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRequest {
    upload: String,
}

/// The value a Run stores for a file input (`runs.params`): what the file
/// is. Serialized only: a request never supplies it. Its path is the
/// Pipeline's, and who sent it is on the Upload.
#[derive(Serialize)]
pub(crate) struct PinnedFile {
    filename: String,
    size: u64,
    sha256: String,
    /// The Run whose file this reuses (s8); never set yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    from_run: Option<String>,
}

/// Why [`check`] refused a dispatch. Nothing of a Run exists yet.
#[derive(Debug, thiserror::Error)]
pub enum FileRefusal {
    /// A file input's value or Upload is not one the Run can take (400).
    #[error("invalid launch parameters: {0}")]
    Invalid(String),
    /// An app named an Upload (403).
    #[error("an app cannot put an Upload into a Run; an agent can only reuse a Run's file")]
    App,
    /// The Upload is already another Run's (409). Only its uploader gets
    /// this far.
    #[error("upload `{upload}` is already used by Run `{run}`")]
    Claimed { upload: String, run: String },
    /// The server cannot store a file (503).
    #[error("{0}")]
    Unavailable(String),
    #[error(transparent)]
    Db(DbError),
}

/// One file input, checked: its Upload. Its bytes are read again when
/// the file is stored, not held from the check (a dispatch holds one file
/// in memory at a time).
struct CheckedFile {
    param: String,
    path: String,
    upload: Upload,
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

/// Check the file inputs `iface` declares against the `supplied` values,
/// before the Run's first row: `None` when it declares none. For each:
/// - the value is `{"upload": "<id>"}`, and no id is named twice;
/// - the caller is a person (`claimant`), and the server can store a file
///   (`storage`);
/// - the Upload was sent by the caller, for `repo`'s org and Project
///   (compared as the registry spells them), and has not expired; else one
///   400 for all of these, which is not an oracle for others' ids;
/// - no Run claimed it (409, naming the Run);
/// - it fits the input's `max_size` and the server's cap;
/// - its staged bytes are there and match its size and sha256; else 400,
///   upload it again. The store reads them again and checks them again
///   ([`CheckedFiles::store`]).
#[allow(clippy::too_many_arguments)] // the dispatch's facts, one each
pub(crate) async fn check<'a>(
    db: &dyn Db,
    storage: Option<FileStorage<'a>>,
    connections: Option<&dyn scarab_forge::ForgeConnectionStore>,
    claimant: Option<&Claimant>,
    repo: &scarab_forge::RepoRef,
    iface: &Interface,
    supplied: &BTreeMap<String, serde_json::Value>,
    now: Timestamp,
) -> Result<Option<CheckedFiles<'a>>, FileRefusal> {
    let declared: Vec<_> = iface
        .inputs
        .iter()
        .filter(|p| p.r#type == ParamType::File)
        .collect();
    if declared.is_empty() {
        return Ok(None);
    }
    let mut named: Vec<(&scarab_pipeline::ParamSpec, String)> = Vec::new();
    let mut seen = BTreeSet::new();
    for spec in declared.iter().copied() {
        let id = requested_upload(&spec.name, supplied.get(&spec.name))?;
        if !seen.insert(id.clone()) {
            return Err(FileRefusal::Invalid(format!(
                "upload `{id}` is named by more than one file input; each file input takes \
                 its own Upload"
            )));
        }
        named.push((spec, id));
    }
    let claimant = match claimant {
        Some(c) if c.may_claim => c,
        Some(_) => return Err(FileRefusal::App),
        None => {
            return Err(FileRefusal::Invalid(format!(
                "`{}`: only a person's dispatch can give a Run a file",
                declared[0].name
            )))
        }
    };
    let Some(storage) = storage else {
        return Err(FileRefusal::Unavailable(
            "this server has no object storage or no Data Depot, so a Run cannot take a file"
                .into(),
        ));
    };
    let owner = run_owner(connections, repo, &claimant.subject).await?;

    let mut entries = Vec::with_capacity(named.len());
    for (spec, id) in named {
        let upload = db
            .upload(&id)
            .await
            .map_err(FileRefusal::Db)?
            .ok_or_else(|| not_yours(&id))?;
        if !owned_by(&upload, connections, &owner, now).await? {
            return Err(not_yours(&id));
        }
        if let Some(run) = &upload.claimed_by_run {
            return Err(FileRefusal::Claimed {
                upload: id,
                run: run.0.clone(),
            });
        }
        let cap = spec
            .max_size
            .map_or(storage.max_bytes, |m| m.min(storage.max_bytes));
        if upload.size > cap {
            return Err(FileRefusal::Invalid(format!(
                "`{}`: upload `{id}` is {} bytes, more than the {cap} this input takes",
                spec.name, upload.size
            )));
        }
        match staged_bytes(storage, &upload).await {
            Ok(_) => {}
            Err(Staged::Mismatch) => {
                return Err(FileRefusal::Invalid(format!(
                    "upload `{id}`: the uploaded file does not match its record; upload it again"
                )))
            }
            Err(Staged::Unread) => {
                return Err(FileRefusal::Unavailable(format!(
                    "could not read upload `{id}` from object storage"
                )))
            }
        }
        let path = scarab_pipeline::file_input_text(spec)
            .ok_or_else(|| {
                FileRefusal::Invalid(format!(
                    "`{}`: the file input declares no `path:`",
                    spec.name
                ))
            })?
            .to_string();
        entries.push(CheckedFile {
            param: spec.name.clone(),
            path,
            upload,
        });
    }
    Ok(Some(CheckedFiles {
        storage,
        owner,
        entries,
    }))
}

/// The Upload id a file input's supplied value names. A text value never
/// reaches here (`resolve_params` refused it); this is the server's check
/// of the object's shape.
fn requested_upload(name: &str, raw: Option<&serde_json::Value>) -> Result<String, FileRefusal> {
    let Some(raw) = raw else {
        return Err(FileRefusal::Invalid(format!(
            "`{name}`: required parameter not supplied"
        )));
    };
    if raw.get("from_run").is_some() {
        return Err(FileRefusal::Invalid(format!(
            "`{name}`: reusing a Run's file is not supported yet; upload the file"
        )));
    }
    serde_json::from_value::<FileRequest>(raw.clone())
        .map(|r| r.upload)
        .map_err(|_| {
            FileRefusal::Invalid(format!(
                "`{name}`: a file input takes an uploaded file: {FILE_INPUT_HINT}"
            ))
        })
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

/// The Upload's staged bytes, read back and checked against its row.
async fn staged_bytes(storage: FileStorage<'_>, upload: &Upload) -> Result<Vec<u8>, Staged> {
    let bytes = match storage.staging.get(&upload.object_key).await {
        Ok(bytes) => bytes,
        Err(scarab_storage::StorageError::NotFound) => return Err(Staged::Mismatch),
        Err(e) => {
            tracing::warn!(upload = %upload.id, error = %e, "run file: could not read a staged upload");
            return Err(Staged::Unread);
        }
    };
    if bytes.len() as u64 != upload.size || format!("{:x}", Sha256::digest(&bytes)) != upload.sha256
    {
        return Err(Staged::Mismatch);
    }
    Ok(bytes)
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
    pub(crate) fn policy_facts(&self) -> Vec<scarab_policy::run_create::FileInput> {
        self.entries
            .iter()
            .map(|e| scarab_policy::run_create::FileInput {
                name: e.param.clone(),
                path: e.path.clone(),
                filename: scarab_policy::schema::FreeText(e.upload.filename.clone()),
                size: e.upload.size,
                sha256: e.upload.sha256.clone(),
                uploader: e.upload.uploader.clone(),
            })
            .collect()
    }

    /// `text` (the resolved params, each file input its path) as the Run
    /// stores them: each file input pinned to what the file is
    /// ([`PinnedFile`]).
    pub(crate) fn stored_params(
        &self,
        text: &BTreeMap<String, serde_json::Value>,
    ) -> BTreeMap<String, serde_json::Value> {
        let mut stored = text.clone();
        for e in &self.entries {
            let pinned = PinnedFile {
                filename: e.upload.filename.clone(),
                size: e.upload.size,
                sha256: e.upload.sha256.clone(),
                from_run: None,
            };
            stored.insert(
                e.param.clone(),
                serde_json::to_value(pinned).unwrap_or(serde_json::Value::Null),
            );
        }
        stored
    }

    /// Once the Run's first row exists: claim every Upload, all or none,
    /// store each file in the Data Depot under the Run's fence for it, and
    /// record the roots. Any failure is [`TriggerError::FileNotStored`],
    /// which ends the Run Failed; [`settle`](Self::settle) then gives the
    /// claims back.
    pub(crate) async fn store(
        &self,
        db: &dyn Db,
        run: &RunId,
        now: Timestamp,
    ) -> Result<(), TriggerError> {
        let ids: Vec<String> = self.entries.iter().map(|e| e.upload.id.clone()).collect();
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
        let mut rows = Vec::with_capacity(self.entries.len());
        for e in &self.entries {
            let id = &e.upload.id;
            let bytes = staged_bytes(self.storage, &e.upload)
                .await
                .map_err(|why| {
                    let why = match why {
                        Staged::Mismatch => format!("upload `{id}` no longer matches its record"),
                        Staged::Unread => format!("could not read upload `{id}` from object storage"),
                    };
                    not_stored(run, why, false)
                })?;
            let root = self
                .storage
                .depot
                .store(&run.0, &e.param, &e.path, &bytes)
                .await
                .map_err(|err| {
                    // The error names the Depot's address: logged, never in
                    // the answer or the Run's reason.
                    tracing::warn!(run = %run.0, param = %e.param, error = %err, "run file: the Data Depot did not store the file");
                    not_stored(run, "the Data Depot did not store the file".into(), false)
                })?;
            rows.push(RunFileRoot {
                param: e.param.clone(),
                path: e.path.clone(),
                root: root.0,
                upload_id: Some(e.upload.id.clone()),
            });
        }
        db.insert_run_file_roots(run, &rows, now).await?;
        Ok(())
    }

    /// After the Run's creation ended: a created Run's staging objects are
    /// deleted (the claimed rows stay; the bucket's lifecycle rule covers a
    /// delete that fails); any other end gives the claims back, a
    /// compare-and-set on `run`, so a claim this Run lost releases nothing
    /// of the Run that won it. Best effort: the uploads sweep releases a
    /// claim of a creation that ended, and the lifecycle rule removes a
    /// staging object left behind.
    pub(crate) async fn settle(&self, db: &dyn Db, run: &RunId, created: bool) {
        if !created {
            if let Err(e) = db.release_upload_claims(run).await {
                tracing::warn!(run = %run.0, error = %e, "run file: could not release the Run's upload claims; the sweep will");
            }
            return;
        }
        for e in &self.entries {
            if let Err(err) = self.storage.staging.delete(&e.upload.object_key).await {
                tracing::warn!(key = %e.upload.object_key, error = %err, "run file: could not delete a staged upload");
            }
        }
    }
}
