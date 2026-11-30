//! The paths a push or pull request changed, read from GitHub's compare and
//! pull request files answers.

use scarab_forge::{ChangedPaths, PathsUnknown};
use serde_json::Value;

/// The most files a GitHub compare answer lists (ADR-0081 §2). GitHub stops
/// there without saying so, so an answer listing this many is
/// [`TooMany`](scarab_forge::PathsUnknown::TooMany).
pub const GITHUB_COMPARE_FILES_MAX: usize = 300;

/// The fields of a GitHub compare answer [`compare_changed_paths`] reads;
/// the rest (the commit list included) is skipped while parsing, never
/// kept. A field that is absent or `null` is `None`; one of another type
/// fails the parse.
#[derive(serde::Deserialize)]
struct CompareAnswer {
    status: Option<String>,
    ahead_by: Option<u64>,
    files: Option<Vec<CompareFile>>,
}

#[derive(serde::Deserialize)]
struct CompareFile {
    filename: Option<String>,
    previous_filename: Option<String>,
}

/// The changed paths in a GitHub compare answer,
/// `GET /repos/{o}/{r}/compare/{before}...{after}` (ADR-0081 §2). Pure, so
/// every rule is tested on fixtures without a network. It parses the whole
/// body: call it off the async runtime (the adapter runs it in
/// `spawn_blocking`).
///
/// A known list comes only from `status: ahead` with `ahead_by` above 0 and a
/// non-empty `files` array of fewer than [`GITHUB_COMPARE_FILES_MAX`]
/// entries: each entry's `filename`, and a rename's `previous_filename`. On
/// `ahead`, `files` is the tree diff from `before` to `after`, so a file
/// changed only in a merge's conflict resolution is in it.
///
/// - `identical`: a known empty list.
/// - `behind` or `diverged`: [`Forced`](PathsUnknown::Forced).
/// - `ahead` with no `files`, or an empty one:
///   [`Incomplete`](PathsUnknown::Incomplete). GitHub can answer an empty
///   `files` for a comparison it did not compute, and an empty known list is
///   the one answer that skips a Pipeline.
/// - [`GITHUB_COMPARE_FILES_MAX`] entries:
///   [`TooMany`](PathsUnknown::TooMany) with that limit.
/// - Anything else (another `status`, no `ahead_by`, a file with no
///   `filename` or an empty one, a body that is not the expected JSON, a field of another
///   type): [`ForgeError`](PathsUnknown::ForgeError).
pub fn compare_changed_paths(body: &[u8]) -> ChangedPaths {
    let unknown = ChangedPaths::Unknown;
    let Ok(answer) = serde_json::from_slice::<CompareAnswer>(body) else {
        return unknown(PathsUnknown::ForgeError);
    };
    match answer.status.as_deref() {
        Some("identical") => return ChangedPaths::Known(Vec::new()),
        Some("behind" | "diverged") => return unknown(PathsUnknown::Forced),
        Some("ahead") => {}
        _ => return unknown(PathsUnknown::ForgeError),
    }
    match answer.ahead_by {
        Some(n) if n > 0 => {}
        _ => return unknown(PathsUnknown::ForgeError),
    }
    let Some(files) = answer.files else {
        return unknown(PathsUnknown::Incomplete);
    };
    if files.is_empty() {
        return unknown(PathsUnknown::Incomplete);
    }
    if files.len() >= GITHUB_COMPARE_FILES_MAX {
        return unknown(PathsUnknown::TooMany {
            limit: GITHUB_COMPARE_FILES_MAX,
        });
    }
    let mut paths = Vec::with_capacity(files.len());
    for file in files {
        // An empty name is no path; dropped later, it could leave a known
        // empty list, the answer that skips a Pipeline.
        let Some(filename) = file.filename.filter(|f| !f.is_empty()) else {
            return unknown(PathsUnknown::ForgeError);
        };
        paths.push(filename);
        paths.extend(file.previous_filename);
    }
    ChangedPaths::from_paths(paths)
}

/// The paths one entry of `GET /repos/{o}/{r}/pulls/{n}/files` names: its
/// `filename`, and the `previous_filename` of a renamed file.
pub(crate) fn pr_file_paths(file: &Value) -> impl Iterator<Item = String> + '_ {
    ["filename", "previous_filename"]
        .into_iter()
        .filter_map(|k| file.get(k).and_then(Value::as_str).map(str::to_string))
}
