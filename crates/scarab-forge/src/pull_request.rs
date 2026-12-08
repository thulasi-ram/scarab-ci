//! Reading a pull request from forge answers and payloads: its head, its
//! origin, and whether an action starts Runs.

use crate::error::ForgeError;

/// The head commit of a pull request from the forge's `GET pulls/{n}`
/// answer: `head.sha`, the same field on GitHub and Forgejo. A missing or
/// malformed one is an error.
pub fn pull_request_head_sha(body: &serde_json::Value) -> Result<String, ForgeError> {
    body.pointer("/head/sha")
        .and_then(serde_json::Value::as_str)
        .filter(|sha| is_commit_sha(sha))
        .map(str::to_string)
        .ok_or_else(|| ForgeError::Malformed("pull request head.sha".into()))
}

/// Where a pull request's head lives, from the forge's `GET pulls/{n}`
/// answer (the same fields on GitHub and Forgejo). Dispatch reads it to decide
/// whether a commit reached through `refs/pull/<n>/head` is fork code
/// (ADR-0086 §9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestOrigin {
    /// `head.sha`.
    pub head_sha: String,
    /// `head.ref`: the branch the pull request comes from. Empty when absent.
    pub head_branch: String,
    /// `head.repo.full_name` equals `base.repo.full_name`. False when either is
    /// absent (a deleted fork): untrusted.
    pub same_repository: bool,
}

/// Parse a [`PullRequestOrigin`] from a `GET pulls/{n}` answer. A missing or
/// malformed `head.sha` is an error.
pub fn pull_request_origin(body: &serde_json::Value) -> Result<PullRequestOrigin, ForgeError> {
    let head_sha = pull_request_head_sha(body)?;
    let name = |p: &str| body.pointer(p).and_then(serde_json::Value::as_str);
    let same_repository = matches!(
        (name("/head/repo/full_name"), name("/base/repo/full_name")),
        (Some(head), Some(base)) if head == base
    );
    Ok(PullRequestOrigin {
        head_sha,
        head_branch: name("/head/ref").unwrap_or_default().to_string(),
        same_repository,
    })
}

/// Whether `s` has the shape of a git commit SHA: 4 to 64 lower-case hex
/// digits (4 is git's shortest abbreviation, 64 a SHA-256 object name).
///
/// A Run's pinned commit reaches `git fetch` in the clone container as an
/// argument, where a value starting with `-` is read as an option
/// (`--upload-pack=<program>` runs that program). The SHA comes from the
/// forge, so every place it enters Scarab checks this: webhook
/// normalization, the dispatch path, and the clone launch.
pub fn is_commit_sha(s: &str) -> bool {
    (4..=64).contains(&s.len()) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether a `pull_request` webhook delivery with this `action` starts Runs.
/// The one place that decides it for every forge adapter.
///
/// A delivery starts Runs only when it changes the code a Run would test:
/// the pull request was opened or reopened, its head moved (GitHub's
/// `synchronize`, Forgejo/Gitea's `synchronized`), or it was `edited` to
/// target another base branch. `base_changed` is that last fact, read by the
/// adapter from its own payload (GitHub's `changes.base`, Forgejo's
/// `changes.ref`). Every other action (closed or merged, labelled, assigned,
/// a review requested, an edit of the title or body, `ready_for_review`, ...)
/// is [`ForgeError::Ignored`] with the reason, so a closed pull request does
/// not run its Pipelines again.
///
/// `ready_for_review` is ignored: Scarab runs draft pull requests like any
/// other, so marking one ready does not change what was tested.
pub fn pull_request_action_starts_runs(action: &str, base_changed: bool) -> Result<(), ForgeError> {
    match action {
        "opened" | "reopened" | "synchronize" | "synchronized" => Ok(()),
        "edited" if base_changed => Ok(()),
        "edited" => Err(ForgeError::Ignored(
            "pull_request action `edited` did not change the base branch".into(),
        )),
        "" => Err(ForgeError::Ignored(
            "pull_request delivery has no action".into(),
        )),
        other => Err(ForgeError::Ignored(format!(
            "pull_request action `{other}` does not change the code under test"
        ))),
    }
}

/// Whether a `release` webhook delivery with this `action` starts Runs.
/// The one place that decides it for every forge adapter.
///
/// Only `published` does: GitHub sends it once for a release, a prerelease
/// and a draft when it is published, beside `created`, `released` or
/// `prereleased` for the same release; Forgejo sends it when a release is
/// published. An edit of the notes, an unpublish or a deletion starts
/// nothing, and a delivery with no action is ignored too. Without this one
/// release started every `on: release` Pipeline up to three times, and
/// again at each edit and at its deletion.
pub fn release_action_starts_runs(action: &str) -> Result<(), ForgeError> {
    match action {
        "published" => Ok(()),
        "" => Err(ForgeError::Ignored("release delivery has no action".into())),
        other => Err(ForgeError::Ignored(format!(
            "release action `{other}` does not publish a release"
        ))),
    }
}

/// The head branch of a `pull_request` webhook payload
/// (`pull_request.head.ref`), for [`Event::PullRequest`]'s `head_branch`.
/// GitHub and Forgejo both send the bare branch name there; a leading
/// `refs/heads/` is dropped should one come. Empty when the payload has none.
pub fn pull_request_head_branch(payload: &serde_json::Value) -> String {
    let r = payload
        .pointer("/pull_request/head/ref")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    r.strip_prefix("refs/heads/").unwrap_or(r).to_string()
}

/// Whether a pull request's `head.ref` names a branch: not empty once a
/// leading `refs/heads/` is dropped, and not another `refs/` ref. A Forgejo
/// or Gitea AGit-flow pull request (pushed to `refs/for/<branch>`, which needs
/// only read access) has its head in the base repository with no branch;
/// its `head.ref` is not a branch name, and its code is fork code.
pub fn pull_request_head_is_branch(head_ref: &str) -> bool {
    let branch = head_ref.strip_prefix("refs/heads/").unwrap_or(head_ref);
    !branch.is_empty() && !branch.starts_with("refs/")
}

#[cfg(test)]
mod tests {

    /// Only a published release starts Runs; every other action GitHub or
    /// Forgejo sends for the same release, and a missing one, is ignored.
    #[test]
    fn only_a_published_release_starts_runs() {
        assert!(super::release_action_starts_runs("published").is_ok());
        for action in [
            "created",
            "released",
            "prereleased",
            "edited",
            "updated",
            "unpublished",
            "deleted",
            "",
        ] {
            assert!(
                matches!(
                    super::release_action_starts_runs(action),
                    Err(crate::ForgeError::Ignored(_))
                ),
                "{action}"
            );
        }
    }

    /// ADR-0083 §5: the pull request head a comment is pinned to, from a
    /// GitHub and a Forgejo `GET pulls/{n}` answer (trimmed to the fields
    /// around `head`), and a refusal of one without a commit id.
    #[test]
    fn a_pull_request_head_is_read_from_both_forges_answers() {
        let github = serde_json::json!({
            "number": 7,
            "state": "open",
            "head": {
                "label": "octocat:widget",
                "ref": "widget",
                "sha": "6dcb09b5b57875f334f61aebed695e2e4193db5e",
                "repo": { "full_name": "octocat/app" }
            },
            "base": { "ref": "main", "sha": "aaaa09b5b57875f334f61aebed695e2e4193db5e" }
        });
        assert_eq!(
            super::pull_request_head_sha(&github).unwrap(),
            "6dcb09b5b57875f334f61aebed695e2e4193db5e"
        );
        let forgejo = serde_json::json!({
            "id": 12,
            "number": 7,
            "state": "open",
            "head": {
                "label": "widget",
                "ref": "widget",
                "sha": "e3f2c1b0a9d8c7b6a5f4e3d2c1b0a9d8c7b6a5f4",
                "repo_id": 3
            },
            "base": { "label": "main", "ref": "main", "sha": "1111c1b0a9d8c7b6a5f4e3d2c1b0a9d8c7b6a5f4" },
            "merge_base": "1111c1b0a9d8c7b6a5f4e3d2c1b0a9d8c7b6a5f4"
        });
        assert_eq!(
            super::pull_request_head_sha(&forgejo).unwrap(),
            "e3f2c1b0a9d8c7b6a5f4e3d2c1b0a9d8c7b6a5f4"
        );
        for bad in [
            serde_json::json!({ "head": { "sha": "--upload-pack=x" } }),
            serde_json::json!({ "head": {} }),
        ] {
            assert!(super::pull_request_head_sha(&bad).is_err(), "{bad}");
        }
    }
}
