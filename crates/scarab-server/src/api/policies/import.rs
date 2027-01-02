//! Planning an import of org Policies from one YAML file: each document is
//! parsed and checked, and matched by name against the org's live
//! Policies, so the editor can show what saving each would do. Nothing is
//! saved: the editor applies the plan through create and update.

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use scarab_identity::Action;
use scarab_policy::ir::{check_policy, Level};
use scarab_policy::policy::{Body, Mode, TypedSetting};
use scarab_policy::store::StoredPolicy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::auth::authorize_scoped;
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::rbac_scope;
use crate::state::AppState;

use super::check::{diagnostic_dto, PolicyDiagnosticDto};
use super::yaml::{
    hidden_line_break, parse_policy_yaml, split_documents, Document, MAX_IMPORT_DOCUMENTS,
    MAX_IMPORT_YAML,
};
use super::{authored_policy, blocking, org_scope, store, store_api_error};

/// `POST …/policies/import/plan`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyImportPlanRequest {
    /// The file: one or more Policies, each its own YAML document, cut at
    /// lines that start with `---`. At most 256 KiB and 256 documents, and
    /// none of U+2028, U+2029, U+0085 and a carriage return not followed by
    /// a line feed (line breaks to YAML that editors do not show, so a line
    /// read as a comment could hold a key). One byte order mark where a
    /// document starts is dropped.
    pub yaml: String,
}

/// What importing the file would do, one row per document, in file order.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyImportPlanDto {
    pub documents: Vec<PolicyImportDocumentDto>,
}

/// One document of the file.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyImportDocumentDto {
    /// 0-based position among the file's documents.
    pub index: usize,
    /// 1-based line of the file where the document's text starts.
    pub line: usize,
    /// `new` (no live org Policy has its name), `unchanged` (one has, with
    /// the same Policy and the same YAML, line endings and trailing line
    /// breaks aside; for one saved as JSON, the same Policy and no `#`
    /// anywhere in the document), `changed` (one has, and differs), or
    /// `error` (it cannot be saved as it is: see `diagnostics`).
    pub status: String,
    /// The Policy's `name`, when the document is a Policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `enforce` or `audit`; a document with no `mode` is `enforce`.
    /// Absent when the document is not a Policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Errors first, then warnings, as `…/policies/check` answers them.
    pub diagnostics: Vec<PolicyDiagnosticDto>,
    /// The live org Policy with this name, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing: Option<PolicyImportExistingDto>,
    /// The document as `POST …/policies` takes it as JSON, when it is a
    /// Policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub policy: Option<Value>,
    /// The document's own text, comments included, without the `---`
    /// lines: what to send as `yaml` to create or update it.
    pub yaml: String,
}

/// The live org Policy an imported document has the name of.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyImportExistingDto {
    pub id: String,
    /// Send as `expected_version` to update it.
    pub version: u64,
    /// `enforce` or `audit`. Changing an enforced Policy needs a step-up.
    pub mode: String,
    /// What the live Policy is: `rules` (CEL rules), or the name of its
    /// typed setting (`libraries_allowed`, `libraries_blocked`,
    /// `plugins_allowed`). Read from the live Policy, not the document.
    pub kind: String,
    /// The live list's entries (its `sources`, or for `plugins_allowed` the
    /// installations whose gates it lets run), when it is a typed setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<String>>,
}

impl From<&StoredPolicy> for PolicyImportExistingDto {
    fn from(p: &StoredPolicy) -> Self {
        let (kind, entries) = match &p.body.body {
            Body::Rules { .. } => ("rules".to_string(), None),
            Body::Setting(s) => {
                let entries = match s {
                    TypedSetting::LibrariesAllowed { sources }
                    | TypedSetting::LibrariesBlocked { sources } => sources,
                    TypedSetting::PluginsAllowed { installations } => installations,
                };
                (s.name().to_string(), Some(entries.clone()))
            }
        };
        PolicyImportExistingDto {
            id: p.id.clone(),
            version: p.version,
            mode: mode_str(p.body.mode),
            kind,
            entries,
        }
    }
}

fn mode_str(m: Mode) -> String {
    match m {
        Mode::Enforce => "enforce",
        Mode::Audit => "audit",
    }
    .to_string()
}

/// Read a YAML file of org Policies and say, for each document, whether
/// saving it would add a Policy, change one, change nothing, or fail, with
/// the same diagnostics `…/policies/check` gives. Documents are matched to
/// the org's live Policies by name; two documents with one name are both
/// errors. Saves nothing. Needs Administer on the org.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/policies/import/plan",
    params(("org" = String, Path, description = "org")),
    request_body = PolicyImportPlanRequest,
    summary = "Plan an import of org Policies from YAML",
    responses(
        (status = 200, body = PolicyImportPlanDto),
        (status = 400, description = "`yaml` over 256 KiB, more than 256 documents, or holding U+2028, U+2029, U+0085 or a carriage return not followed by a line feed"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "policies not configured")
    )
)]
pub(crate) async fn plan_org_policy_import(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<PolicyImportPlanRequest>,
) -> Result<Json<PolicyImportPlanDto>, ApiError> {
    authorize_scoped(
        &st,
        &headers,
        Action::Administer,
        Some(&rbac_scope(&org, None)),
    )
    .await?;
    if body.yaml.len() > MAX_IMPORT_YAML {
        return Err(ApiError::BadRequest(format!(
            "`yaml` is at most {MAX_IMPORT_YAML} bytes; this one is {}",
            body.yaml.len()
        )));
    }
    let live = store(&st)?
        .list(&org_scope(&org))
        .await
        .map_err(store_api_error)?;
    if let Some(why) = hidden_line_break(&body.yaml) {
        return Err(ApiError::BadRequest(format!("`yaml`: {why}")));
    }
    let rows = blocking(move || plan(&body.yaml, &live)).await??;
    Ok(Json(PolicyImportPlanDto { documents: rows }))
}

/// The plan for `file` against the org's `live` Policies.
fn plan(file: &str, live: &[StoredPolicy]) -> Result<Vec<PolicyImportDocumentDto>, ApiError> {
    let documents = split_documents(file);
    if documents.len() > MAX_IMPORT_DOCUMENTS {
        return Err(ApiError::BadRequest(format!(
            "the file holds {} documents; an import reads at most {MAX_IMPORT_DOCUMENTS}",
            documents.len()
        )));
    }
    let by_name: BTreeMap<&str, &StoredPolicy> =
        live.iter().map(|p| (p.name.as_str(), p)).collect();
    let mut rows: Vec<PolicyImportDocumentDto> = documents
        .into_iter()
        .enumerate()
        .map(|(index, doc)| row(index, doc, &by_name))
        .collect();

    // A name two documents share: saving both would make the second
    // overwrite the first, so neither is saved.
    let mut seen: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for r in &rows {
        if let Some(n) = &r.name {
            seen.entry(n.clone()).or_default().push(r.index);
        }
    }
    for (name, at) in seen.into_iter().filter(|(_, at)| at.len() > 1) {
        let shown: Vec<String> = at.iter().map(|i| (i + 1).to_string()).collect();
        for &i in &at {
            let r = &mut rows[i];
            r.status = "error".into();
            r.diagnostics.insert(
                0,
                PolicyDiagnosticDto {
                    at: "name".into(),
                    ..PolicyDiagnosticDto::not_a_policy(format!(
                        "documents {} of this file are all named `{name}`; give each its own \
                         name",
                        shown.join(", ")
                    ))
                },
            );
        }
    }
    Ok(rows)
}

/// One document's row, before names are compared across the file.
fn row(
    index: usize,
    doc: Document,
    live: &BTreeMap<&str, &StoredPolicy>,
) -> PolicyImportDocumentDto {
    let mut out = PolicyImportDocumentDto {
        index,
        line: doc.line,
        status: "error".into(),
        name: None,
        mode: None,
        diagnostics: Vec::new(),
        existing: None,
        policy: None,
        yaml: String::new(),
    };
    let parsed = parse_policy_yaml(&doc.text)
        .map_err(|e| e.to_string())
        .and_then(|raw| authored_policy(raw).map_err(|e| format!("invalid Policy: {e}")));
    out.yaml = doc.text;
    let policy = match parsed {
        Ok(p) => p,
        Err(message) => {
            out.diagnostics
                .push(PolicyDiagnosticDto::not_a_policy(message));
            return out;
        }
    };
    out.name = Some(policy.name.clone());
    out.mode = Some(mode_str(policy.mode));
    out.policy = serde_json::to_value(&policy).ok();
    let existing = live.get(policy.name.as_str()).copied();
    out.existing = existing.map(PolicyImportExistingDto::from);

    let checked = check_policy(&policy, Level::Org);
    out.diagnostics
        .extend(checked.errors.iter().map(|d| diagnostic_dto("error", d)));
    out.diagnostics
        .extend(checked.warnings().map(|d| diagnostic_dto("warning", d)));
    out.status = if !checked.errors.is_empty() {
        "error"
    } else {
        match existing {
            None => "new",
            Some(p) if p.body == policy && same_text(p.source.as_deref(), &out.yaml) => "unchanged",
            Some(_) => "changed",
        }
    }
    .to_string();
    out
}

/// Whether a document's text is what the live Policy already holds, so
/// that importing an exported file saves nothing.
///
/// - A Policy saved from YAML: the stored text, as it would come back from a
///   file (split as one, which drops a `---` line of its own), equals the
///   document once both have `\n` line ends and no trailing line breaks.
/// - A Policy saved as JSON has no text: its export is a rendering with no
///   comments, so the document is the same while it holds no `#` at all.
///   Any `#` may start a comment, which is kept by saving the text; a `#`
///   inside a quoted string costs one extra version.
fn same_text(stored: Option<&str>, doc: &str) -> bool {
    match stored {
        Some(text) => {
            let as_read = match split_documents(text).as_slice() {
                [one] => one.text.clone(),
                _ => text.to_string(),
            };
            comparable(&as_read) == comparable(doc)
        }
        None => !doc.contains('#'),
    }
}

/// `text` with `\n` line ends and no trailing line breaks.
fn comparable(text: &str) -> String {
    text.replace("\r\n", "\n")
        .trim_end_matches('\n')
        .to_string()
}
