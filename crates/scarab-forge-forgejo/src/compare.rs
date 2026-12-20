//! Reading a Forgejo compare answer: whether a branch holds a commit, and
//! the paths a push changed. Pure, so every rule is tested on fixtures.

use scarab_forge::{ChangedPaths, ForgeError, PathsUnknown};

use crate::client::not_json;

/// The fields of a Forgejo compare answer [`compare_changed_paths`] reads;
/// the rest of the answer is skipped while parsing, never kept. A field
/// that is absent or `null` is `None`; one of another type fails the parse.
#[derive(serde::Deserialize)]
struct CompareAnswer {
    commits: Option<Vec<CompareCommit>>,
    total_commits: Option<u64>,
}

#[derive(serde::Deserialize)]
struct CompareCommit {
    sha: Option<String>,
    files: Option<Vec<CompareFile>>,
    parents: Option<Vec<CompareParent>>,
}

#[derive(serde::Deserialize)]
struct CompareParent {
    sha: Option<String>,
}

#[derive(serde::Deserialize)]
struct CompareFile {
    filename: Option<String>,
}

/// Whether a Forgejo compare answer for `{sha}...{branch}` lists a commit
/// whose parents include `sha`. Forgejo lists the commits from the merge base
/// of the two to the branch, so a commit of the branch with `sha` as a parent
/// puts `sha` in the branch's history. An answer whose list is absent, or
/// shorter than its `total_commits`, proves nothing. Pure, for tests without
/// a network; it parses the whole body, so call it off the async runtime.
pub fn compare_lists_child_of(body: &[u8], sha: &str) -> Result<bool, ForgeError> {
    let answer: CompareAnswer = serde_json::from_slice(body).map_err(not_json)?;
    let Some(commits) = &answer.commits else {
        return Ok(false);
    };
    if answer.total_commits != Some(commits.len() as u64) {
        return Ok(false);
    }
    Ok(commits.iter().any(|c| {
        c.parents
            .iter()
            .flatten()
            .any(|p| p.sha.as_deref() == Some(sha))
    }))
}

/// The changed paths in a Forgejo compare answer,
/// `GET /repos/{o}/{r}/compare/{before}...{after}` (ADR-0081 §2), for a push
/// from `before` to `after`. Pure, so every rule is tested on fixtures
/// without a network. It parses the whole body: call it off the async
/// runtime (the adapter runs it in `spawn_blocking`).
///
/// Forgejo has no tree diff of two commits. Its answer lists every commit in
/// merge-base..`after`, each with its own `files` (its diff against its first
/// parent, from `git log --name-status -m --first-parent --no-renames`) and
/// `parents`, and `total_commits`. In order:
///
/// 1. **Complete?** `commits` or `total_commits` absent or `null`,
///    `total_commits` not the number of listed commits, `after` not listed,
///    or a listed commit whose `files` or `parents` is absent or `null`:
///    [`Incomplete`](PathsUnknown::Incomplete).
/// 2. **Fast-forward?** Only when some listed commit has `before` among its
///    parents, in any position: then `before` is an ancestor of `after` and
///    the list holds every commit between them. Otherwise
///    [`Forced`](PathsUnknown::Forced).
/// 3. **First-parent line.** From `after`, follow each commit's first parent
///    through the listed commits. Reaching `before`, the list is the union of
///    the files of the commits on that line: every path that differs between
///    `before` and `after`, merge resolutions included (and possibly a path
///    that changed and changed back). Leaving the listed commits first:
///    [`MergedHead`](PathsUnknown::MergedHead), because a merge whose
///    first-parent line misses `before` can drop a change of `before`'s that
///    no listed commit shows. A merge on that line (two parents or more)
///    that lists no files is [`Incomplete`](PathsUnknown::Incomplete): a
///    forge that does not list a merge's diff against its first parent
///    answers that way for every clean merge, and a known empty list is the
///    one answer that skips a Pipeline.
///
/// An answer that is not the expected JSON (a field of another type, a
/// commit with no `sha`, a `sha` listed twice, a file with an empty name) is
/// [`ForgeError`](PathsUnknown::ForgeError); 3,000 paths or more is
/// [`TooMany`](PathsUnknown::TooMany).
pub fn compare_changed_paths(before: &str, after: &str, body: &[u8]) -> ChangedPaths {
    use std::collections::HashMap;
    let unknown = ChangedPaths::Unknown;
    let Ok(answer) = serde_json::from_slice::<CompareAnswer>(body) else {
        return unknown(PathsUnknown::ForgeError);
    };
    let Some(commits) = &answer.commits else {
        return unknown(PathsUnknown::Incomplete);
    };
    if answer.total_commits != Some(commits.len() as u64) {
        return unknown(PathsUnknown::Incomplete);
    }
    // sha -> (parent shas, files)
    let mut listed: HashMap<&str, (Vec<&str>, &Vec<CompareFile>)> = HashMap::new();
    for commit in commits {
        let Some(sha) = commit.sha.as_deref() else {
            return unknown(PathsUnknown::ForgeError);
        };
        let Some(files) = &commit.files else {
            return unknown(PathsUnknown::Incomplete);
        };
        // A root commit lists `parents: []`; no key at all is an answer
        // that does not say, read as incomplete rather than as a root.
        let Some(parents) = &commit.parents else {
            return unknown(PathsUnknown::Incomplete);
        };
        let Some(parents) = parents
            .iter()
            .map(|p| p.sha.as_deref())
            .collect::<Option<Vec<&str>>>()
        else {
            return unknown(PathsUnknown::ForgeError);
        };
        // A commit listed twice: which entry is the commit is not known.
        if listed.insert(sha, (parents, files)).is_some() {
            return unknown(PathsUnknown::ForgeError);
        }
    }
    if !listed.contains_key(after) {
        return unknown(PathsUnknown::Incomplete);
    }
    if !listed
        .values()
        .any(|(parents, _)| parents.contains(&before))
    {
        return unknown(PathsUnknown::Forced);
    }
    let mut paths = Vec::new();
    let mut at = after;
    // Each step visits a listed commit, and the step after the last listed
    // one finds its parent unlisted (MergedHead): more steps than that is a
    // cycle.
    for _ in 0..=listed.len() {
        let Some((parents, files)) = listed.get(at) else {
            return unknown(PathsUnknown::MergedHead);
        };
        if parents.len() >= 2 && files.is_empty() {
            return unknown(PathsUnknown::Incomplete);
        }
        for file in files.iter() {
            // An empty name is no path: dropped later, a merge listing only
            // it would pass the check above and leave a known empty list.
            let Some(name) = file.filename.as_ref().filter(|n| !n.is_empty()) else {
                return unknown(PathsUnknown::ForgeError);
            };
            paths.push(name.clone());
        }
        match parents.first() {
            Some(&parent) if parent == before => return ChangedPaths::from_paths(paths),
            Some(&parent) => at = parent,
            None => return unknown(PathsUnknown::MergedHead),
        }
    }
    unknown(PathsUnknown::ForgeError)
}
