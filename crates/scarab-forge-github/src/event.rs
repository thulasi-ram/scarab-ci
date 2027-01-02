//! Webhook payload to the canonical [`Event`]: pure, so it unit-tests without
//! a network.

use scarab_forge::{Event, ForgeError, RepoRef, WebhookDelivery};
use serde_json::Value;

/// Normalize a GitHub webhook delivery into the canonical [`Event`]. Pure: no
/// I/O, so it exercises the full mapping in unit tests. Unknown/administrative
/// events (e.g. `ping`) are reported as [`ForgeError::UnsupportedEvent`] for the
/// caller to acknowledge-and-ignore.
pub fn normalize(delivery: &WebhookDelivery) -> Result<Event, ForgeError> {
    let p = &*scarab_forge::without_nul(&delivery.payload);
    let actor = actor_of(p);
    let actor_id = actor_id_of(p);
    match delivery.event.as_str() {
        "push" => {
            let repo = repo_of(p)?;
            let r#ref = string_at(p, "ref")?;
            let after = string_at(p, "after")?;
            if let Some(tag) = r#ref.strip_prefix("refs/tags/") {
                // A deleted tag has no commit to build. `after` is not kept:
                // for an annotated tag it is the tag object, and the server
                // resolves the tag to its commit (GH 285).
                if scarab_forge::push_deletes_ref(p) {
                    return Err(ForgeError::Ignored(format!("the push deleted tag `{tag}`")));
                }
                Ok(Event::Tag {
                    actor,
                    actor_id,
                    repo,
                    tag: tag.to_string(),
                    sha: String::new(),
                })
            } else {
                // The head commit message — source of the run Headline (its first
                // line = the commit subject; ADR-0057). Absent on a
                // branch-delete push (no head commit) → empty, no headline.
                let message = p
                    .pointer("/head_commit/message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if !scarab_forge::is_commit_sha(&after) {
                    return Err(ForgeError::Malformed("after is not a commit SHA".into()));
                }
                // GitHub sends no commit total and its compare needs no
                // commit limit: `per_page=1` lists one commit (ADR-0081 §3).
                let changed_paths = scarab_forge::push_payload_paths(p, None);
                Ok(Event::Push {
                    actor,
                    actor_id,
                    repo,
                    r#ref,
                    before: p
                        .get("before")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    after,
                    message,
                    changed_paths,
                })
            }
        }
        "pull_request" => {
            // Closed, merged, labelled, ... deliveries start nothing. An
            // `edited` one starts Runs only when its base branch changed
            // (`changes.base`).
            let action = p.get("action").and_then(Value::as_str).unwrap_or_default();
            let base_changed = p.pointer("/changes/base").is_some_and(|v| !v.is_null());
            scarab_forge::pull_request_action_starts_runs(action, base_changed)?;
            let repo = repo_of(p)?;
            let number = p
                .pointer("/pull_request/number")
                .and_then(Value::as_u64)
                .ok_or_else(|| ForgeError::Malformed("pull_request.number".into()))?;
            let head = p
                .pointer("/pull_request/head/sha")
                .and_then(Value::as_str)
                .filter(|sha| scarab_forge::is_commit_sha(sha))
                .ok_or_else(|| ForgeError::Malformed("pull_request.head.sha".into()))?
                .to_string();
            // Fork PR: the head repo differs from the base (this) repo.
            let base_repo = p.pointer("/repository/full_name").and_then(Value::as_str);
            let head_repo = p
                .pointer("/pull_request/head/repo/full_name")
                .and_then(Value::as_str);
            // Not a fork only when both names are present and equal. An absent
            // head repo (a deleted fork) or an absent base name is a fork
            // (untrusted). The server then confirms a same-repo head branch
            // with the forge before it trusts it.
            let fork = !matches!(
                (base_repo, head_repo),
                (Some(base), Some(head_repo)) if head_repo == base
            );
            // The PR title — source of the run Headline (ADR-0057) — and the base
            // branch (`base ← head` display). Display/audit only; both are
            // deliberately kept out of Event::context(). Absent → empty.
            let title = p
                .pointer("/pull_request/title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let base = p
                .pointer("/pull_request/base/ref")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Ok(Event::PullRequest {
                actor,
                actor_id,
                repo,
                number,
                head,
                title,
                base,
                head_branch: scarab_forge::pull_request_head_branch(p),
                fork,
            })
        }
        "release" => {
            let action = p.get("action").and_then(Value::as_str).unwrap_or_default();
            scarab_forge::release_action_starts_runs(action)?;
            let repo = repo_of(p)?;
            let tag = p
                .pointer("/release/tag_name")
                .and_then(Value::as_str)
                .ok_or_else(|| ForgeError::Malformed("release.tag_name".into()))?
                .to_string();
            Ok(Event::Release {
                actor,
                actor_id,
                repo,
                tag,
                sha: String::new(),
            })
        }
        "issue_comment" => {
            let repo = repo_of(p)?;
            let issue = p
                .pointer("/issue/number")
                .and_then(Value::as_u64)
                .ok_or_else(|| ForgeError::Malformed("issue.number".into()))?;
            let body = p
                .pointer("/comment/body")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            // A comment on a pull request carries `issue.pull_request`.
            let pull_request = p
                .pointer("/issue/pull_request")
                .is_some_and(|v| !v.is_null());
            Ok(Event::Comment {
                actor,
                actor_id,
                repo,
                issue,
                body,
                pull_request,
            })
        }
        other => Err(ForgeError::UnsupportedEvent(other.to_string())),
    }
}

/// Extract the **Actor** — the event's `sender.login` (the account that caused
/// the delivery). A display/audit fact, not authorization input, so a missing
/// sender degrades to an empty login (read back as `Event::actor() == None`)
/// rather than failing the whole normalization.
fn actor_of(payload: &Value) -> String {
    payload
        .pointer("/sender/login")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// The sender's immutable account id (`sender.id`), the key identity links
/// resolve the Actor by (ADR-0069). Empty when the payload carried none.
fn actor_id_of(payload: &Value) -> String {
    match payload.pointer("/sender/id") {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

/// Extract the `repository` coordinate (`owner.login` / `name`) from a payload.
fn repo_of(payload: &Value) -> Result<RepoRef, ForgeError> {
    let owner = payload
        .pointer("/repository/owner/login")
        .and_then(Value::as_str)
        .ok_or_else(|| ForgeError::Malformed("repository.owner.login".into()))?;
    let name = payload
        .pointer("/repository/name")
        .and_then(Value::as_str)
        .ok_or_else(|| ForgeError::Malformed("repository.name".into()))?;
    Ok(RepoRef {
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

fn string_at(payload: &Value, key: &str) -> Result<String, ForgeError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ForgeError::Malformed(key.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn delivery(event: &str, payload: Value) -> WebhookDelivery {
        WebhookDelivery {
            id: "d1".into(),
            event: event.into(),
            signature: None,
            payload,
        }
    }

    /// The sender's immutable account id is what identity links resolve the
    /// Actor by (ADR-0069); a payload without one leaves it unset.
    #[test]
    fn the_actor_id_is_the_sender_id() {
        let push = |sender: Value| {
            json!({
                "ref": "refs/heads/main",
                "after": "abc123",
                "repository": { "name": "app", "owner": { "login": "acme" } },
                "sender": sender
            })
        };
        let linked = json!({ "login": "octocat", "id": 583231 });
        let event = normalize(&delivery("push", push(linked))).unwrap();
        assert_eq!(event.actor_id(), Some("583231"));
        let event = normalize(&delivery("push", push(json!({ "login": "octocat" })))).unwrap();
        assert_eq!(event.actor_id(), None);
    }

    /// Kills: a push whose pusher's name holds a NUL, which no try of the
    /// delivery could store.
    #[test]
    fn a_nul_in_a_payload_is_dropped() {
        let push = |sender: &str, message: &str| {
            json!({
                "ref": "refs/heads/main",
                "after": "abc123",
                "head_commit": { "message": message },
                "repository": { "name": "app", "owner": { "login": "acme" } },
                "sender": { "login": sender }
            })
        };
        assert_eq!(
            normalize(&delivery("push", push("octo\0cat", "a\0b"))).unwrap(),
            normalize(&delivery("push", push("octocat", "ab"))).unwrap(),
        );
    }

    #[test]
    fn normalizes_push_and_tag() {
        let base = |r#ref: &str| {
            json!({
                "ref": r#ref,
                "after": "abc123",
                "head_commit": { "message": "fix: handle empty input\n\nbody line" },
                "repository": { "name": "app", "owner": { "login": "acme" } },
                "sender": { "login": "octocat" }
            })
        };
        assert_eq!(
            normalize(&delivery("push", base("refs/heads/main"))).unwrap(),
            Event::Push {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: RepoRef {
                    owner: "acme".into(),
                    name: "app".into()
                },
                r#ref: "refs/heads/main".into(),
                before: String::new(),
                after: "abc123".into(),
                // The full head-commit message is parsed onto the event; the
                // Headline extractor (scarab-forge) later takes its first line.
                message: "fix: handle empty input\n\nbody line".into(),
                // No `before`, and `after` is not a full commit id.
                changed_paths: scarab_forge::ChangedPaths::Unknown(
                    scarab_forge::PathsUnknown::BadPayload
                ),
            }
        );
        // A push to a tag ref normalizes to Tag. `after` here is a tag
        // object id (an annotated tag), and the event does not take it: the
        // server resolves the tag to its commit (GH 285).
        let mut annotated = base("refs/tags/v1.2.3");
        annotated["after"] = json!("7a9".repeat(13) + "7");
        assert_eq!(
            normalize(&delivery("push", annotated)).unwrap(),
            Event::Tag {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: RepoRef {
                    owner: "acme".into(),
                    name: "app".into()
                },
                tag: "v1.2.3".into(),
                sha: String::new(),
            }
        );
    }

    /// A push that deletes a tag starts nothing: GitHub sends `deleted` and
    /// an all-zero `after`.
    #[test]
    fn a_push_that_deletes_a_tag_is_ignored() {
        let deleted = |flag: bool, after: &str| {
            json!({
                "ref": "refs/tags/v1",
                "after": after,
                "deleted": flag,
                "repository": { "name": "app", "owner": { "login": "acme" } },
                "sender": { "login": "octocat" }
            })
        };
        for payload in [
            deleted(true, &"0".repeat(40)),
            deleted(false, &"0".repeat(40)),
            deleted(true, &"a".repeat(40)),
        ] {
            assert!(
                matches!(
                    normalize(&delivery("push", payload.clone())),
                    Err(ForgeError::Ignored(_))
                ),
                "{payload}"
            );
        }
    }

    /// Only `published` of a release starts Runs; GitHub's `created`,
    /// `released`, `edited` and `deleted` for the same release do not.
    #[test]
    fn only_a_published_release_normalizes() {
        let release = |action: &str| {
            json!({
                "action": action,
                "release": { "tag_name": "v1" },
                "repository": { "name": "app", "owner": { "login": "acme" } },
                "sender": { "login": "octocat" }
            })
        };
        assert_eq!(
            normalize(&delivery("release", release("published"))).unwrap(),
            Event::Release {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: RepoRef {
                    owner: "acme".into(),
                    name: "app".into()
                },
                tag: "v1".into(),
                sha: String::new(),
            }
        );
        for action in ["created", "released", "prereleased", "edited", "deleted"] {
            assert!(
                matches!(
                    normalize(&delivery("release", release(action))),
                    Err(ForgeError::Ignored(_))
                ),
                "{action}"
            );
        }
    }

    #[test]
    fn normalizes_pull_request_and_detects_fork() {
        // Same-repo PR (head repo == base) → not a fork.
        let internal = json!({
            "action": "opened",
            "pull_request": {
                "number": 42,
                "title": "feat: add the widget",
                "base": { "ref": "main" },
                "head": { "sha": "feedface", "ref": "feat/widget", "repo": { "full_name": "acme/app" } }
            },
            "repository": { "name": "app", "owner": { "login": "acme" }, "full_name": "acme/app" },
            "sender": { "login": "octocat" }
        });
        assert_eq!(
            normalize(&delivery("pull_request", internal)).unwrap(),
            Event::PullRequest {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: RepoRef {
                    owner: "acme".into(),
                    name: "app".into()
                },
                number: 42,
                head: "feedface".into(),
                // Parsed from pull_request.title / pull_request.base.ref (ADR-0057);
                // the title feeds the Headline, the base the `base ← head` display.
                title: "feat: add the widget".into(),
                base: "main".into(),
                // pull_request.head.ref, the branch the PR comes from.
                head_branch: "feat/widget".into(),
                fork: false,
            }
        );

        // Head repo differs from base → a fork PR.
        let fork = json!({
            "action": "opened",
            "pull_request": {
                "number": 7,
                "head": { "sha": "abc1234", "ref": "main", "repo": { "full_name": "contributor/app" } }
            },
            "repository": { "name": "app", "owner": { "login": "acme" }, "full_name": "acme/app" }
        });
        let event = normalize(&delivery("pull_request", fork)).unwrap();
        assert!(event.is_fork_code(), "head repo != base → fork");
        // A base repository name missing from the delivery is a fork too,
        // whatever the head repo says.
        let no_base = json!({
            "action": "opened",
            "pull_request": {
                "number": 7,
                "head": { "sha": "abc1234", "ref": "main", "repo": { "full_name": "acme/app" } }
            },
            "repository": { "name": "app", "owner": { "login": "acme" } }
        });
        assert!(
            normalize(&delivery("pull_request", no_base))
                .unwrap()
                .is_fork_code(),
            "no base name → fork"
        );
        // A fork PR's head branch is the fork's branch name, as GitHub sends it.
        assert!(
            matches!(&event, Event::PullRequest { head_branch, .. } if head_branch == "main"),
            "{event:?}"
        );
    }

    /// The push `after` and the pull request head SHA become the Run's pinned
    /// commit, which the clone container hands to `git fetch` as an argument.
    /// One that is not a hex SHA is malformed (red team 2026-10-30).
    #[test]
    fn a_commit_sha_that_is_not_hex_is_malformed() {
        for sha in [
            "--upload-pack=touch /tmp/pwned;git-upload-pack",
            "-c core.sshCommand=id",
            "main; id",
            "HEAD",
            "",
        ] {
            let push = json!({
                "ref": "refs/heads/main",
                "after": sha,
                "repository": { "name": "app", "owner": { "login": "acme" } }
            });
            assert!(
                matches!(
                    normalize(&delivery("push", push)),
                    Err(ForgeError::Malformed(_))
                ),
                "push after {sha:?} was accepted"
            );
            let pr = json!({
                "action": "synchronize",
                "pull_request": {
                    "number": 7,
                    "head": { "sha": sha, "repo": { "full_name": "acme/app" } }
                },
                "repository": { "name": "app", "owner": { "login": "acme" }, "full_name": "acme/app" }
            });
            assert!(
                matches!(
                    normalize(&delivery("pull_request", pr)),
                    Err(ForgeError::Malformed(_))
                ),
                "pull request head {sha:?} was accepted"
            );
        }
    }

    /// Only actions that change the code under test start Runs: opened,
    /// reopened, synchronize, and edited with a base branch change. A closed
    /// (or merged) pull request ran its Pipelines again before (0.6.1).
    #[test]
    fn only_code_changing_pull_request_actions_normalize() {
        let pr = |action: &str, changes: Value| {
            json!({
                "action": action,
                "changes": changes,
                "pull_request": {
                    "number": 7,
                    "merged": action == "closed",
                    "head": { "sha": "feedface", "repo": { "full_name": "acme/app" } }
                },
                "repository": { "name": "app", "owner": { "login": "acme" }, "full_name": "acme/app" }
            })
        };
        for action in ["opened", "reopened", "synchronize"] {
            assert!(
                matches!(
                    normalize(&delivery("pull_request", pr(action, Value::Null))),
                    Ok(Event::PullRequest { number: 7, .. })
                ),
                "{action} starts Runs"
            );
        }
        let base =
            json!({ "base": { "ref": { "from": "develop" }, "sha": { "from": "abc1234" } } });
        assert!(matches!(
            normalize(&delivery("pull_request", pr("edited", base))),
            Ok(Event::PullRequest { .. })
        ));
        for (action, changes) in [
            ("edited", json!({ "title": { "from": "old" } })),
            ("edited", Value::Null),
            ("closed", Value::Null),
            ("labeled", Value::Null),
            ("unlabeled", Value::Null),
            ("assigned", Value::Null),
            ("review_requested", Value::Null),
            ("ready_for_review", Value::Null),
            ("converted_to_draft", Value::Null),
            ("", Value::Null),
        ] {
            assert!(
                matches!(
                    normalize(&delivery("pull_request", pr(action, changes.clone()))),
                    Err(ForgeError::Ignored(_))
                ),
                "{action:?} with changes {changes} must start nothing"
            );
        }
    }

    #[test]
    fn unknown_event_is_unsupported_and_malformed_is_reported() {
        assert!(matches!(
            normalize(&delivery("ping", json!({ "zen": "x" }))),
            Err(ForgeError::UnsupportedEvent(e)) if e == "ping"
        ));
        // A push missing its repository is malformed, not a panic.
        assert!(matches!(
            normalize(&delivery(
                "push",
                json!({ "ref": "refs/heads/main", "after": "x" })
            )),
            Err(ForgeError::Malformed(_))
        ));
    }
}
