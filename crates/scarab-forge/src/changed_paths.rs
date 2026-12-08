//! The paths a trigger changed, or why they are unknown.

use serde::{Deserialize, Serialize};

use crate::caps::{CHANGED_PATHS_MAX, COMPARE_BODY_MAX_BYTES, PUSH_COMPARE_COMMITS_MAX};
use crate::ForgeError;

/// The repository paths a trigger changed, as a `when:` reads them through
/// `event.changed_paths` (git-bug 418f55e), or the reason they are unknown.
/// Unknown is not the same as an empty list: an empty list says the trigger
/// changed no file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangedPaths {
    /// Every path, sorted, each once.
    Known(Vec<String>),
    Unknown(PathsUnknown),
}

impl Default for ChangedPaths {
    fn default() -> Self {
        ChangedPaths::Unknown(PathsUnknown::NotGiven)
    }
}

impl ChangedPaths {
    /// A known list from `paths`: sorted and deduplicated, empty entries
    /// dropped. [`TooMany`](PathsUnknown::TooMany) when there are
    /// [`CHANGED_PATHS_MAX`] or more.
    pub fn from_paths(paths: impl IntoIterator<Item = String>) -> Self {
        let set: std::collections::BTreeSet<String> =
            paths.into_iter().filter(|p| !p.is_empty()).collect();
        if set.len() >= CHANGED_PATHS_MAX {
            return ChangedPaths::Unknown(PathsUnknown::TooMany {
                limit: CHANGED_PATHS_MAX,
            });
        }
        ChangedPaths::Known(set.into_iter().collect())
    }

    /// Put the list into a `{ "event": { … } }` context, with
    /// `event.changed_paths_known` saying whether it is known:
    ///
    /// - known: `event.changed_paths` is the list and
    ///   `event.changed_paths_known` is `true`;
    /// - unknown for a reason: `event.changed_paths` is absent and
    ///   `event.changed_paths_known` is `false`;
    /// - [`NotFetched`](PathsUnknown::NotFetched): both are absent, as the
    ///   forge has not been asked yet. A `when:` evaluated then treats both
    ///   as not yet decided, and the server asks the forge before the answer
    ///   counts.
    pub fn apply_to(&self, ctx: &mut serde_json::Value) {
        let Some(event) = ctx
            .get_mut("event")
            .and_then(serde_json::Value::as_object_mut)
        else {
            return;
        };
        match self {
            ChangedPaths::Known(paths) => {
                event.insert(CHANGED_PATHS_FIELD.into(), serde_json::json!(paths));
                event.insert(CHANGED_PATHS_KNOWN_FIELD.into(), serde_json::json!(true));
            }
            ChangedPaths::Unknown(PathsUnknown::NotFetched) => {
                event.remove(CHANGED_PATHS_FIELD);
                event.remove(CHANGED_PATHS_KNOWN_FIELD);
            }
            ChangedPaths::Unknown(_) => {
                event.remove(CHANGED_PATHS_FIELD);
                event.insert(CHANGED_PATHS_KNOWN_FIELD.into(), serde_json::json!(false));
            }
        }
    }
}

/// The `event` field a `when:` reads the changed paths from.
const CHANGED_PATHS_FIELD: &str = "changed_paths";

/// The `event` field a `when:` reads to learn whether the changed paths are
/// known: `true` for a known list (empty included), `false` for an unknown
/// one, for every trigger kind that has no changed paths too.
const CHANGED_PATHS_KNOWN_FIELD: &str = "changed_paths_known";

/// Why a trigger's changed paths are unknown (git-bug 418f55e, ADR-0081).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathsUnknown {
    /// The trigger kind has no changed paths (a tag, a cron fire, a
    /// dispatch, a comment, a release, a follow-up).
    NotGiven,
    /// A push or pull request whose changed files have not been asked of the
    /// forge yet.
    NotFetched,
    /// The push created the branch: there is no earlier commit to compare with.
    NewBranch,
    /// The push was forced: the branch's earlier head is not an ancestor of
    /// the new one.
    Forced,
    /// The push deleted the ref.
    Deleted,
    /// The forge answered 404: it no longer has the earlier head, or Scarab
    /// can no longer read the repository.
    NotFound,
    /// The branch's earlier head is an ancestor of the new head but not on its
    /// first-parent line (Forgejo), so no listed commit's files cover it.
    MergedHead,
    /// The forge's answer did not list every pushed commit or file.
    Incomplete,
    /// `limit` or more files changed: the most the source lists, or
    /// [`CHANGED_PATHS_MAX`].
    TooMany { limit: usize },
    /// More than [`PUSH_COMPARE_COMMITS_MAX`] commits were pushed, so the
    /// changed files were not asked for.
    TooManyCommits,
    /// The forge's changed files answer was over [`COMPARE_BODY_MAX_BYTES`].
    TooLarge,
    /// The push payload's commit ids are not commit ids.
    BadPayload,
    /// The forge's changed files request failed.
    ForgeError,
    /// The forge did not list the changed files within
    /// [`CHANGED_FILES_TIMEOUT_SECS`].
    TimedOut,
}

/// How long the server waits for a push's or pull request's changed files
/// (git-bug 418f55e, ADR-0081 §7). A webhook delivery is answered only after
/// its Runs are created, and GitHub marks a delivery failed when it gets no
/// answer within 10 seconds; the same delivery also reads and compiles the
/// Pipeline files. Half of that budget goes to the files request. Past it the
/// paths are unknown, so the Run still starts.
pub const CHANGED_FILES_TIMEOUT_SECS: u64 = 5;

impl PathsUnknown {
    /// The reason, as the Run's event log states it.
    pub fn reason(&self) -> String {
        match self {
            PathsUnknown::NotGiven => "this trigger does not say which files changed".into(),
            PathsUnknown::NotFetched => "the changed files were not asked for".into(),
            PathsUnknown::NewBranch => "new branch".into(),
            PathsUnknown::Forced => "forced push".into(),
            PathsUnknown::Deleted => "the push deleted the branch".into(),
            PathsUnknown::NotFound => "the forge answered 404: it no longer has the earlier \
                 head (removed after a forced push), or Scarab can no longer read the \
                 repository"
                .into(),
            PathsUnknown::MergedHead => {
                "the branch's earlier head is not on the new head's first-parent line".into()
            }
            PathsUnknown::Incomplete => {
                "the forge's answer did not list every pushed commit or file".into()
            }
            PathsUnknown::TooMany { limit } => format!("{limit} or more files changed"),
            PathsUnknown::TooManyCommits => format!(
                "more than {PUSH_COMPARE_COMMITS_MAX} commits were pushed, so the changed \
                 files were not asked for"
            ),
            PathsUnknown::TooLarge => format!(
                "the forge's changed files answer was over {} MiB",
                COMPARE_BODY_MAX_BYTES / (1024 * 1024)
            ),
            PathsUnknown::BadPayload => "the push payload's commit ids are not commit ids".into(),
            PathsUnknown::ForgeError => "the forge did not answer the changed files request".into(),
            PathsUnknown::TimedOut => format!(
                "the forge did not list the changed files within \
                 {CHANGED_FILES_TIMEOUT_SECS} seconds"
            ),
        }
    }
}

/// What a push's two commit ids alone say of its changed paths (ADR-0081
/// §1), before any request: [`Deleted`](PathsUnknown::Deleted) when `after`
/// is all zeros, [`NewBranch`](PathsUnknown::NewBranch) when `before` is,
/// [`BadPayload`](PathsUnknown::BadPayload) when either is not a full commit
/// id ([`is_full_commit_id`]), a known empty list when they are equal.
/// `None` means the forge has to be asked.
///
/// The adapters' [`ForgePort::push_changed_paths`] calls this before it
/// builds a URL, as well as [`push_payload_paths`] at normalize time: the ids
/// go into a URL path, and an event read back with no `before` (its serde
/// default) has an empty one.
pub fn push_ids_answer(before: &str, after: &str) -> Option<ChangedPaths> {
    let unknown = |why| Some(ChangedPaths::Unknown(why));
    if is_zero_sha(after) {
        return unknown(PathsUnknown::Deleted);
    }
    if is_zero_sha(before) {
        return unknown(PathsUnknown::NewBranch);
    }
    if !is_full_commit_id(before) || !is_full_commit_id(after) {
        return unknown(PathsUnknown::BadPayload);
    }
    (before == after).then(|| ChangedPaths::Known(Vec::new()))
}

/// What a GitHub or Forgejo push payload says of its changed paths without a
/// request (ADR-0081 §1). [`NotFetched`](PathsUnknown::NotFetched) when the
/// forge's compare API has to be asked; otherwise the reason the paths are
/// unknown, or a known empty list for a push that did not move the branch.
///
/// In order: `deleted` or `after` all zeros, `created` or `before` all zeros,
/// `forced` (GitHub only), ids that are not full commit ids, a
/// `total_commits` over `commits_max` (Forgejo, [`PUSH_COMPARE_COMMITS_MAX`];
/// `None` for GitHub, which sends no total), `before` equal to `after`.
///
/// The payload's per-commit file lists are not read: they miss merge
/// resolutions, and Forgejo's do not show a forced push (ADR-0081).
pub fn push_payload_paths(payload: &serde_json::Value, commits_max: Option<u64>) -> ChangedPaths {
    use serde_json::Value;
    let flag = |k: &str| payload.get(k).and_then(Value::as_bool) == Some(true);
    let sha = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or_default();
    let unknown = ChangedPaths::Unknown;
    if push_deletes_ref(payload) {
        return unknown(PathsUnknown::Deleted);
    }
    if flag("created") || is_zero_sha(sha("before")) {
        return unknown(PathsUnknown::NewBranch);
    }
    if flag("forced") {
        return unknown(PathsUnknown::Forced);
    }
    if !is_full_commit_id(sha("before")) || !is_full_commit_id(sha("after")) {
        return unknown(PathsUnknown::BadPayload);
    }
    if let (Some(max), Some(total)) = (
        commits_max,
        payload.get("total_commits").and_then(Value::as_u64),
    ) {
        if total > max {
            return unknown(PathsUnknown::TooManyCommits);
        }
    }
    push_ids_answer(sha("before"), sha("after"))
        .unwrap_or(ChangedPaths::Unknown(PathsUnknown::NotFetched))
}

/// Whether a GitHub or Forgejo push payload deletes its ref: `deleted` is
/// set or `after` is all zeros. A push that deletes a tag starts nothing;
/// one that deletes a branch is still pinned for the head rule (ADR-0083
/// §5) before the server answers it.
pub fn push_deletes_ref(payload: &serde_json::Value) -> bool {
    use serde_json::Value;
    payload.get("deleted").and_then(Value::as_bool) == Some(true)
        || is_zero_sha(
            payload
                .get("after")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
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

/// Whether `sha` is all zeros: the `before` of a push that created its ref,
/// or the `after` of one that deleted it.
pub fn is_zero_sha(sha: &str) -> bool {
    !sha.is_empty() && sha.bytes().all(|b| b == b'0')
}

/// Whether `s` is a full commit id: 40 (SHA-1) or 64 (SHA-256) lower-case hex
/// digits. A push's `before` and `after` must be, before an adapter puts them
/// into a compare URL: an abbreviation is ambiguous and a branch name is
/// accepted by both compare APIs but names a ref that moves.
pub fn is_full_commit_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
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

    use super::*;

    /// 3000 paths is unknown, never a list cut at the cap, and the reason
    /// names the limit that was reached.
    #[test]
    fn too_many_names_the_limit_that_was_reached() {
        let many: Vec<String> = (0..CHANGED_PATHS_MAX).map(|i| format!("f{i}")).collect();
        let ChangedPaths::Unknown(why) = ChangedPaths::from_paths(many) else {
            panic!("3000 paths must be unknown");
        };
        assert!(
            why.reason().contains(&CHANGED_PATHS_MAX.to_string()),
            "{why:?}"
        );
        let github = PathsUnknown::TooMany { limit: 300 }.reason();
        assert!(
            github.contains("300") && !github.contains("3000"),
            "{github}"
        );
    }

    /// A push payload decides its paths without a request only for the facts
    /// it carries; everything else is asked of the forge (ADR-0081 §1).
    #[test]
    fn a_push_payload_decides_only_what_it_carries() {
        let zero = "0000000000000000000000000000000000000000";
        let push = |extra: serde_json::Value| {
            let mut p = serde_json::json!({
                "before": "1111111111111111111111111111111111111111",
                "after": "2222222222222222222222222222222222222222",
                "total_commits": 1,
                "commits": [{"added": ["README.md"]}],
            });
            for (k, v) in extra.as_object().unwrap() {
                p[k] = v.clone();
            }
            p
        };
        let unknown = ChangedPaths::Unknown;
        let cases = [
            (serde_json::json!({}), unknown(PathsUnknown::NotFetched)),
            (
                serde_json::json!({"commits": []}),
                unknown(PathsUnknown::NotFetched),
            ),
            (
                serde_json::json!({"deleted": true}),
                unknown(PathsUnknown::Deleted),
            ),
            (
                serde_json::json!({"after": zero}),
                unknown(PathsUnknown::Deleted),
            ),
            (
                serde_json::json!({"created": true}),
                unknown(PathsUnknown::NewBranch),
            ),
            (
                serde_json::json!({"before": zero}),
                unknown(PathsUnknown::NewBranch),
            ),
            (
                serde_json::json!({"forced": true}),
                unknown(PathsUnknown::Forced),
            ),
            (
                serde_json::json!({"after": "1111111111111111111111111111111111111111"}),
                ChangedPaths::Known(vec![]),
            ),
        ];
        for (extra, want) in cases {
            for max in [None, Some(PUSH_COMPARE_COMMITS_MAX)] {
                assert_eq!(
                    push_payload_paths(&push(extra.clone()), max),
                    want,
                    "{extra} with max {max:?}"
                );
            }
        }
        let total = |n: u64| push(serde_json::json!({ "total_commits": n }));
        assert_eq!(
            push_payload_paths(
                &total(PUSH_COMPARE_COMMITS_MAX),
                Some(PUSH_COMPARE_COMMITS_MAX)
            ),
            unknown(PathsUnknown::NotFetched)
        );
        assert_eq!(
            push_payload_paths(
                &total(PUSH_COMPARE_COMMITS_MAX + 1),
                Some(PUSH_COMPARE_COMMITS_MAX)
            ),
            unknown(PathsUnknown::TooManyCommits)
        );
        assert_eq!(
            push_payload_paths(&total(PUSH_COMPARE_COMMITS_MAX + 1), None),
            unknown(PathsUnknown::NotFetched),
            "GitHub sends no total and has no commit limit"
        );
        assert!(!is_zero_sha(""), "an absent sha is not a zero sha");
    }

    /// The ids go into a URL path: anything but 40 or 64 lower-case hex digits
    /// is a bad payload, a branch name included, since both compare APIs
    /// would accept it and compare against a ref that moves.
    #[test]
    fn ids_that_are_not_commit_ids_are_a_bad_payload() {
        let after = "2222222222222222222222222222222222222222";
        let bad = [
            "",
            "main",
            "111111111111111111111111111111111111111",
            "11111111111111111111111111111111111111111",
            "111111111111111111111111111111111111111g",
            "1111111111111111111111111111111111111111/../x",
            "ABCDEF1111111111111111111111111111111111",
        ];
        for before in bad {
            assert_eq!(
                push_ids_answer(before, after),
                Some(ChangedPaths::Unknown(PathsUnknown::BadPayload)),
                "{before:?}"
            );
            assert_eq!(
                push_ids_answer(after, before),
                Some(ChangedPaths::Unknown(PathsUnknown::BadPayload)),
                "{before:?} as after"
            );
        }
        let (b64, a64) = ("1".repeat(64), "2".repeat(64));
        assert_eq!(
            push_ids_answer(&b64, &a64),
            None,
            "SHA-256 ids are asked for"
        );
        assert_eq!(
            push_ids_answer(&"0".repeat(64), &a64),
            Some(ChangedPaths::Unknown(PathsUnknown::NewBranch))
        );
    }

    /// Each reason is the text the Run's event log shows; none is empty, no
    /// two read the same, and the ones with a number name it.
    #[test]
    fn every_unknown_paths_reason_is_its_own_sentence() {
        let all = [
            PathsUnknown::NotGiven,
            PathsUnknown::NotFetched,
            PathsUnknown::NewBranch,
            PathsUnknown::Forced,
            PathsUnknown::Deleted,
            PathsUnknown::NotFound,
            PathsUnknown::MergedHead,
            PathsUnknown::Incomplete,
            PathsUnknown::TooMany {
                limit: CHANGED_PATHS_MAX,
            },
            PathsUnknown::TooManyCommits,
            PathsUnknown::TooLarge,
            PathsUnknown::BadPayload,
            PathsUnknown::ForgeError,
            PathsUnknown::TimedOut,
        ];
        let reasons: std::collections::BTreeSet<String> =
            all.iter().map(PathsUnknown::reason).collect();
        assert_eq!(reasons.len(), all.len(), "{reasons:?}");
        assert!(reasons.iter().all(|r| !r.trim().is_empty()));
        assert!(PathsUnknown::TimedOut
            .reason()
            .contains(&format!("{CHANGED_FILES_TIMEOUT_SECS} seconds")));
        assert!(PathsUnknown::TooManyCommits
            .reason()
            .contains(&PUSH_COMPARE_COMMITS_MAX.to_string()));
    }
}
