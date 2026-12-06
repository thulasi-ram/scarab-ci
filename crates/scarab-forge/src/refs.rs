//! Repositories, commits and refs, and encoding ref names and paths into
//! forge API URLs.

use serde::{Deserialize, Serialize};

/// A **forge coordinate** — `{owner, name}` as the forge addresses a
/// repository (ADR-0046, CONTEXT §4.5). External and mutable (a forge
/// rename/transfer changes it); carried by `Event`/`Status`; the *only*
/// concept named "Repo". Resolved to a governed `Project` via a
/// `ForgeConnection`. The forge it lives on is bound by the connection
/// (registry ticket), not carried here.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RepoRef {
    pub owner: String,
    pub name: String,
}

/// A Project (repository) name as Scarab compares it: ASCII case folded.
/// GitHub and Forgejo both name a repository case-insensitively (`Web-API`
/// and `web-api` are one repository, and an owner cannot hold both), and
/// their names are ASCII, so two Project names are one Project exactly when
/// their keys are equal. Every Project-keyed governance lookup compares this
/// way: Environment eligibility, overlays, privilege grants, Policy matches
/// and the Project lookup itself. Postgres compares the same key as
/// `lower(project COLLATE "C")`, which folds ASCII only, as this does.
pub fn project_name_key(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// A resolved commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub sha: String,
    pub message: String,
}

/// Whether a [`ForgeRef`] is a branch or a tag — the discoverable-ref kinds the
/// port surfaces (ADR-0046). Recent-commits / open-PR head-refs are out of
/// scope for v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefKind {
    Branch,
    Tag,
}

/// A branch or tag on the forge with the commit it points at, for a ref picker
/// (ADR-0046). `sha` is the **full** commit SHA — truncating to a short SHA is
/// a presentation concern for the caller, kept consistent with [`Commit::sha`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeRef {
    pub kind: RefKind,
    pub name: String,
    pub sha: String,
}

/// Apply [`ForgePort::list_refs`]'s optional `query` to an already-fetched ref
/// list — the shared post-fetch filter for adapters whose forge API has no
/// server-side name search. A case-insensitive substring match on the ref name;
/// a blank/absent query passes everything through.
pub fn filter_refs(refs: Vec<ForgeRef>, query: Option<&str>) -> Vec<ForgeRef> {
    match query.map(str::trim).filter(|q| !q.is_empty()) {
        None => refs,
        Some(q) => {
            let needle = q.to_lowercase();
            refs.into_iter()
                .filter(|r| r.name.to_lowercase().contains(&needle))
                .collect()
        }
    }
}

/// Percent-encode `s` as one URL path segment or one query value: every byte
/// except the RFC 3986 unreserved characters (`A-Z a-z 0-9 - . _ ~`) is
/// written as `%XX`, `/` included. For a value a caller typed, such as a
/// dispatch ref, that an adapter puts into a forge API URL.
pub fn encode_url_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A branch or tag name as URL path segments, each written with
/// [`encode_url_component`] and joined by `/`, for an adapter's single-ref
/// lookup ([`ForgePort::ref_commit`]). `None` for a name no Git ref can have:
/// empty, an empty segment, or a segment that starts with `.` (which covers
/// `.` and `..`, so the path never leaves the endpoint it was put in).
pub fn ref_name_path(name: &str) -> Option<String> {
    let segments: Vec<&str> = name.split('/').collect();
    if name.is_empty() || segments.iter().any(|s| s.is_empty() || s.starts_with('.')) {
        return None;
    }
    Some(
        segments
            .iter()
            .map(|s| encode_url_component(s))
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// A repository file or directory path as URL path segments, each written
/// with [`encode_url_component`] and joined by `/`, for an adapter's file
/// reads ([`ForgePort::read_file_at_ref`], [`ForgePort::list_dir_at_ref`]).
/// A `?`, `#` or `%` in a segment is sent encoded, so it can neither add a
/// query parameter nor cut the URL short (pre-release review 0.14.0 A1).
/// `None` for a path no file of a repository has: empty, or with an empty,
/// `.` or `..` segment (Git stores none), so the request never leaves the
/// repository it names. A segment may start with `.` (`.scarab`).
///
/// [`ForgePort::read_file_at_ref`]: crate::ForgePort::read_file_at_ref
/// [`ForgePort::list_dir_at_ref`]: crate::ForgePort::list_dir_at_ref
pub fn repo_path_url(path: &str) -> Option<String> {
    let segments: Vec<&str> = path.split('/').collect();
    if segments
        .iter()
        .any(|s| s.is_empty() || *s == "." || *s == "..")
    {
        return None;
    }
    Some(
        segments
            .iter()
            .map(|s| encode_url_component(s))
            .collect::<Vec<_>>()
            .join("/"),
    )
}
