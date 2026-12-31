//! The files a Run took for its `type: file` inputs, as the Run page shows
//! them (ADR 0096 §6): what each file is, where it sits, who uploaded it
//! and when, and the Run it was reused from.

use std::collections::BTreeMap;

use scarab_engine::{Db, DbError, RunId};
use scarab_pipeline::params::{ParamSpec, ParamType};
use serde::Serialize;
use utoipa::ToSchema;

use crate::base::people;
use crate::launch::given::files::PinnedFile;

/// A Run named by id, with its per-repo number when it has one.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunRefDto {
    pub id: String,
    /// The Run's `#N`; absent for a Run with none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<i64>,
}

/// One file a Run took for a `type: file` input. Whether it has expired is
/// the Run's `snapshot_retention`: the file expires with the Run's other
/// fences.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunFileParamDto {
    /// The input's name.
    pub name: String,
    /// The name the uploader gave the file. Untrusted text.
    pub filename: String,
    /// Its size in bytes.
    pub size: u64,
    /// Its sha256, lowercase hex.
    pub sha256: String,
    /// Where the Pipeline's Steps find it: the input's `path:`.
    pub path: String,
    /// The handle of the person who uploaded it; for a reused file, the
    /// person who uploaded it first. Absent when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uploader: Option<String>,
    /// When it was uploaded, epoch millis; for a reused file, the first
    /// upload. Absent when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uploaded_at: Option<i64>,
    /// The Run whose file this Run reused. Absent for a file uploaded for
    /// this Run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_run: Option<RunRefDto>,
}

impl people::ShowsPeople for RunFileParamDto {
    fn refs(&self) -> Vec<&str> {
        self.uploader.as_deref().into_iter().collect()
    }
    fn show(&mut self, people: &people::People) {
        if let Some(by) = &mut self.uploader {
            people.show_one(by);
        }
    }
}

/// The Run's `type: file` inputs, `(name, path)`, from the IR stored on
/// the Run; empty when there is none or it does not decode.
fn declared_file_inputs(ir: Option<serde_json::Value>) -> Vec<(String, String)> {
    let Some(inputs) = ir
        .as_ref()
        .and_then(|ir| ir.get("interface")?.get("inputs"))
        .cloned()
    else {
        return Vec::new();
    };
    let specs: Vec<ParamSpec> = serde_json::from_value(inputs).unwrap_or_default();
    specs
        .into_iter()
        .filter(|p| p.r#type == ParamType::File)
        .filter_map(|p| Some((p.name, p.path?)))
        .collect()
}

/// The `path:` the Run's Pipeline declares for its `type: file` input
/// `name`, from the IR stored on the Run; `None` when it declares no such
/// file input.
pub(crate) fn declared_file_path(ir: Option<serde_json::Value>, name: &str) -> Option<String> {
    declared_file_inputs(ir)
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, path)| path)
}

/// One entry per file input of `run` with a stored file, in declaration
/// order: its stored value (`params`) and the row at the declared path. A
/// Library placement of the same input is another row of the same bytes,
/// not listed. Uploaders are Principal ids; show them through
/// [`people::shown`].
pub(crate) async fn file_params_of(
    db: &dyn Db,
    run: &RunId,
    params: &BTreeMap<String, serde_json::Value>,
) -> Result<Vec<RunFileParamDto>, DbError> {
    // A Run with a file always pins it in `params`: one with none reads
    // nothing more.
    if !params.keys().any(|k| PinnedFile::of(params, k).is_some()) {
        return Ok(Vec::new());
    }
    let declared = declared_file_inputs(db.run_ir(run).await?);
    if declared.is_empty() {
        return Ok(Vec::new());
    }
    let rows = db.run_file_roots(run).await?;
    let mut out = Vec::with_capacity(declared.len());
    for (name, path) in declared {
        let Some(stored) = PinnedFile::of(params, &name) else {
            continue;
        };
        let Some(row) = rows.iter().find(|r| r.param == name && r.path == path) else {
            continue;
        };
        let upload = match &row.upload_id {
            Some(id) => db.upload(id).await?,
            None => None,
        };
        let from_run = match &row.from_run {
            Some(src) => Some(RunRefDto {
                id: src.0.clone(),
                number: db.run_number(src).await?,
            }),
            None => None,
        };
        out.push(RunFileParamDto {
            name,
            filename: stored.filename().to_string(),
            size: stored.size(),
            sha256: stored.sha256().to_string(),
            path,
            uploader: upload.as_ref().map(|u| u.uploader.clone()),
            uploaded_at: upload.as_ref().map(|u| u.created_at.0),
            from_run,
        });
    }
    Ok(out)
}
