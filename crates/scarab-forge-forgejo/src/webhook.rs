//! Inbound webhook handling: HMAC verification of a delivery and its
//! payload normalized into the canonical [`Event`]. Pure, so it unit-tests
//! without a network.

use hmac::{Hmac, Mac};
use scarab_forge::{Event, ForgeError, RepoRef, WebhookDelivery};
use serde_json::Value;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// Verify a Forgejo/Gitea `X-Forgejo-Signature` / `X-Gitea-Signature` header
/// (plain lowercase hex, no `sha256=` prefix) against the raw body and the
/// webhook secret. Constant-time.
pub fn verify_signature(
    secret: &[u8],
    body: &[u8],
    header: Option<&str>,
) -> Result<(), ForgeError> {
    let hex = header.ok_or(ForgeError::BadSignature)?;
    let provided = decode_hex(hex).ok_or(ForgeError::BadSignature)?;
    // A zero-length key is no secret: anyone can compute its HMAC.
    if secret.is_empty() {
        return Err(ForgeError::BadSignature);
    }
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|_| ForgeError::BadSignature)?;
    mac.update(body);
    mac.verify_slice(&provided)
        .map_err(|_| ForgeError::BadSignature)
}

/// Compute the hex signature Forgejo would send for `body` under `secret`.
pub fn sign_hex(secret: &[u8], body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(body);
    to_hex(&mac.finalize().into_bytes())
}

/// Normalize a Forgejo webhook delivery into the canonical [`Event`]. Pure.
/// The payload shape is Gitea-lineage: close to GitHub's but `owner` may carry
/// `username` instead of `login`, and PR bodies always carry `number` at the
/// top level too.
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
                // line = the commit subject; ADR-0057). Forgejo carries
                // `head_commit.message` like GitHub. Absent → empty, no headline.
                let message = p
                    .pointer("/head_commit/message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if !scarab_forge::is_commit_sha(&after) {
                    return Err(ForgeError::Malformed("after is not a commit SHA".into()));
                }
                // Forgejo sends `total_commits`; over the limit no compare is
                // asked for (ADR-0081 §3).
                let changed_paths = scarab_forge::push_payload_paths(
                    p,
                    Some(scarab_forge::PUSH_COMPARE_COMMITS_MAX),
                );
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
            // Forgejo sends label, assignee, milestone, review-request and
            // new-commit deliveries under this one event, told apart by
            // `action` (`synchronized` for new commits). A base branch change
            // is `edited` with `changes.ref`.
            let action = p.get("action").and_then(Value::as_str).unwrap_or_default();
            let base_changed = p.pointer("/changes/ref").is_some_and(|v| !v.is_null());
            scarab_forge::pull_request_action_starts_runs(action, base_changed)?;
            let repo = repo_of(p)?;
            let number = p
                .get("number")
                .or_else(|| p.pointer("/pull_request/number"))
                .and_then(Value::as_u64)
                .ok_or_else(|| ForgeError::Malformed("pull_request number".into()))?;
            let head = p
                .pointer("/pull_request/head/sha")
                .and_then(Value::as_str)
                .filter(|sha| scarab_forge::is_commit_sha(sha))
                .ok_or_else(|| ForgeError::Malformed("pull_request.head.sha".into()))?
                .to_string();
            let base_repo = p.pointer("/repository/full_name").and_then(Value::as_str);
            let head_repo = p
                .pointer("/pull_request/head/repo/full_name")
                .and_then(Value::as_str);
            // The repository's own code only when the head is a branch of
            // this repository: the head repo is this one and `head.ref` names
            // a branch. An AGit-flow pull request (pushed to `refs/for/…`) has
            // its head in this repository but on no branch; it is fork code,
            // as is a delivery missing either repository name.
            let head_ref = p
                .pointer("/pull_request/head/ref")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let fork = !matches!(
                (base_repo, head_repo),
                (Some(base), Some(head_repo)) if head_repo == base
            ) || !scarab_forge::pull_request_head_is_branch(head_ref);
            // The PR title — source of the run Headline (ADR-0057) — and the base
            // branch (`base ← head` display). Forgejo carries both like GitHub.
            // Display/audit only; both stay out of Event::context(). Absent → empty.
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
            // A comment on a pull request carries `is_pull: true`, and its
            // issue a `pull_request` object.
            let pull_request = p.pointer("/is_pull").and_then(Value::as_bool) == Some(true)
                || p.pointer("/issue/pull_request")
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

/// Extract the **Actor** — the event's `sender` login. Forgejo, like its repo
/// owner, uses `login` on most payloads and `username` on some — accept either.
/// A display/audit fact, not authorization input, so a missing sender degrades
/// to an empty login (read back as `Event::actor() == None`) rather than failing
/// normalization.
fn actor_of(payload: &Value) -> String {
    payload
        .pointer("/sender/login")
        .or_else(|| payload.pointer("/sender/username"))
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

/// Extract the repository coordinate. Forgejo sends `owner.login` on most
/// payloads but `owner.username` on some — accept either.
fn repo_of(payload: &Value) -> Result<RepoRef, ForgeError> {
    let owner = payload
        .pointer("/repository/owner/login")
        .or_else(|| payload.pointer("/repository/owner/username"))
        .and_then(Value::as_str)
        .ok_or_else(|| ForgeError::Malformed("repository.owner".into()))?;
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

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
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

    #[test]
    fn signature_round_trips_and_rejects_tampering() {
        let body = br#"{"zen":"forgejo"}"#;
        let sig = sign_hex(b"s3cret", body);
        assert!(verify_signature(b"s3cret", body, Some(&sig)).is_ok());
        assert!(verify_signature(b"wrong", body, Some(&sig)).is_err());
        assert!(verify_signature(b"s3cret", b"tampered", Some(&sig)).is_err());
        assert!(verify_signature(b"s3cret", body, None).is_err());
    }

    /// A zero-length key is no secret: anyone can compute its HMAC, so a
    /// delivery signed with it is refused (review RT-L3).
    #[test]
    fn an_empty_secret_verifies_nothing() {
        let body = br#"{"zen":"forgejo"}"#;
        let sig = sign_hex(b"", body);
        assert!(verify_signature(b"", body, Some(&sig)).is_err());
    }

    /// The sender's immutable account id is what identity links resolve the
    /// Actor by (ADR-0069); a payload without one leaves it unset.
    #[test]
    fn the_actor_id_is_the_sender_id() {
        let push = |sender: Value| {
            json!({
                "ref": "refs/heads/main",
                "after": "abc123",
                "repository": { "name": "app", "owner": { "username": "acme" } },
                "sender": sender
            })
        };
        let linked = json!({ "login": "octocat", "id": 583231 });
        let event = normalize(&delivery("push", push(linked))).unwrap();
        assert_eq!(event.actor_id(), Some("583231"));
        let event = normalize(&delivery("push", push(json!({ "login": "octocat" })))).unwrap();
        assert_eq!(event.actor_id(), None);
    }

    /// Kills: a push whose author's name holds a NUL, which no try of the
    /// delivery could store.
    #[test]
    fn a_nul_in_a_payload_is_dropped() {
        let push = |sender: &str, message: &str| {
            json!({
                "ref": "refs/heads/main",
                "after": "abc123",
                "commits": [{ "author": { "name": sender } }],
                "head_commit": { "message": message },
                "repository": { "name": "app", "owner": { "username": "acme" } },
                "sender": { "username": sender }
            })
        };
        assert_eq!(
            normalize(&delivery("push", push("pu\0sher", "a\0b"))).unwrap(),
            normalize(&delivery("push", push("pusher", "ab"))).unwrap(),
        );
    }

    #[test]
    fn normalizes_push_tag_and_owner_username_variant() {
        // Forgejo may send owner.username instead of owner.login — and the same
        // for the sender, which we normalize to the Actor.
        let payload = json!({
            "ref": "refs/heads/main",
            "after": "abc123",
            "head_commit": { "message": "chore: bump deps\n\ndetails" },
            "repository": { "name": "app", "owner": { "username": "acme" } },
            "sender": { "username": "pusher" }
        });
        assert_eq!(
            normalize(&delivery("push", payload)).unwrap(),
            Event::Push {
                actor: "pusher".into(),
                actor_id: String::new(),
                repo: RepoRef {
                    owner: "acme".into(),
                    name: "app".into()
                },
                r#ref: "refs/heads/main".into(),
                before: String::new(),
                after: "abc123".into(),
                // Forgejo carries head_commit.message like GitHub — the Headline
                // extractor takes its first line (ADR-0057).
                message: "chore: bump deps\n\ndetails".into(),
                // No `before`, and `after` is not a full commit id.
                changed_paths: scarab_forge::ChangedPaths::Unknown(
                    scarab_forge::PathsUnknown::BadPayload
                ),
            }
        );
        // `after` is an annotated tag's object id; the event does not take
        // it, the server resolves the tag to its commit (GH 285).
        let tag = json!({
            "ref": "refs/tags/v2",
            "after": "7a9".repeat(13) + "7",
            "repository": { "name": "app", "owner": { "login": "acme" } }
        });
        assert!(matches!(
            normalize(&delivery("push", tag)).unwrap(),
            Event::Tag { tag, sha, .. } if tag == "v2" && sha.is_empty()
        ));
        // A push that deletes the tag starts nothing.
        let deleted = json!({
            "ref": "refs/tags/v2",
            "after": "0".repeat(40),
            "repository": { "name": "app", "owner": { "login": "acme" } }
        });
        assert!(matches!(
            normalize(&delivery("push", deleted)),
            Err(ForgeError::Ignored(_))
        ));
    }

    /// Only `published` of a release starts Runs; Forgejo's `updated` and
    /// `deleted` for the same release do not.
    #[test]
    fn only_a_published_release_normalizes() {
        let release = |action: &str| {
            json!({
                "action": action,
                "release": { "tag_name": "v1" },
                "repository": { "name": "app", "owner": { "login": "acme" } }
            })
        };
        assert!(matches!(
            normalize(&delivery("release", release("published"))).unwrap(),
            Event::Release { tag, sha, .. } if tag == "v1" && sha.is_empty()
        ));
        for action in ["updated", "deleted", ""] {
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
    fn normalizes_pull_request_with_top_level_number_and_detects_fork() {
        let fork = json!({
            "action": "opened",
            "number": 9,
            "pull_request": {
                "title": "fix: the login redirect",
                "base": { "ref": "develop" },
                "head": {
                    "sha": "abc1234",
                    "ref": "fix/login-redirect",
                    "repo": { "full_name": "contributor/app" }
                }
            },
            "repository": { "name": "app", "owner": { "login": "acme" }, "full_name": "acme/app" }
        });
        let event = normalize(&delivery("pull_request", fork)).unwrap();
        assert!(event.is_fork_code());
        // Title, base and head branch are parsed onto the event (ADR-0057):
        // the title feeds the Headline, the branches the `head → base`
        // display. A fork PR's head branch is the fork's branch name.
        assert!(matches!(
            &event,
            Event::PullRequest { number: 9, title, base, head_branch, .. }
                if title == "fix: the login redirect"
                    && base == "develop"
                    && head_branch == "fix/login-redirect"
        ));
    }

    /// What Forgejo sent for a pull request that a read collaborator opened
    /// with a push to `refs/for/main` (git-bug 14a694f): the head repository is
    /// the base one, so only `head.ref` says that it is fork code. The API
    /// answers the same.
    #[test]
    fn a_recorded_agit_pull_request_is_fork_code() {
        let sent: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/agit_pull_request_webhook.json"
        ))
        .unwrap();
        let read: Value =
            serde_json::from_str(include_str!("../tests/fixtures/agit_pull.json")).unwrap();
        let base = &sent["repository"]["full_name"];
        for pr in [&sent["pull_request"], &read] {
            assert_eq!(&pr["head"]["repo"]["full_name"], base);
            assert_eq!(
                pr["head"]["ref"],
                format!("refs/pull/{}/head", sent["number"])
            );
        }
        assert!(normalize(&delivery("pull_request", sent))
            .unwrap()
            .is_fork_code());
    }

    /// A pull request whose head is in this repository is its own code only
    /// when `head.ref` names a branch. An AGit-flow pull request (pushed to
    /// `refs/for/<branch>` with read access) has its head here on no branch.
    /// The `head.ref` values below are the shapes the code refuses;
    /// [`a_recorded_agit_pull_request_is_fork_code`] reads what a Forgejo sends.
    #[test]
    fn a_same_repository_pull_request_is_fork_code_unless_its_head_is_a_branch() {
        let pr = |head: Value| {
            json!({
                "action": "opened",
                "number": 9,
                "pull_request": { "head": head },
                "repository": { "name": "app", "owner": { "login": "acme" }, "full_name": "acme/app" }
            })
        };
        let own = pr(json!({
            "sha": "abc1234", "ref": "feature", "repo": { "full_name": "acme/app" }
        }));
        assert!(!normalize(&delivery("pull_request", own))
            .unwrap()
            .is_fork_code());
        for head_ref in [
            Some("refs/pull/9/head"),
            Some("refs/for/main/topic"),
            Some(""),
            None,
        ] {
            let mut head = json!({ "sha": "abc1234", "repo": { "full_name": "acme/app" } });
            if let Some(r) = head_ref {
                head["ref"] = json!(r);
            }
            assert!(
                normalize(&delivery("pull_request", pr(head)))
                    .unwrap()
                    .is_fork_code(),
                "head.ref {head_ref:?} is not a branch: fork code"
            );
        }
        // A delivery missing the base repository's name is fork code too.
        let no_base = json!({
            "action": "opened",
            "number": 9,
            "pull_request": { "head": {
                "sha": "abc1234", "ref": "feature", "repo": { "full_name": "acme/app" }
            } },
            "repository": { "name": "app", "owner": { "login": "acme" } }
        });
        assert!(normalize(&delivery("pull_request", no_base))
            .unwrap()
            .is_fork_code());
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
                "action": "synchronized",
                "number": 9,
                "pull_request": {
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

    /// Forgejo sends every pull request sub-event as `pull_request`, told
    /// apart by `action`. Only opened, reopened, synchronized (new commits)
    /// and edited with `changes.ref` (base branch changed) start Runs.
    #[test]
    fn only_code_changing_pull_request_actions_normalize() {
        let pr = |action: &str, changes: Value| {
            json!({
                "action": action,
                "number": 9,
                "changes": changes,
                "pull_request": {
                    "merged": action == "closed",
                    "head": { "sha": "abc1234", "repo": { "full_name": "acme/app" } }
                },
                "repository": { "name": "app", "owner": { "login": "acme" }, "full_name": "acme/app" }
            })
        };
        for action in ["opened", "reopened", "synchronized"] {
            assert!(
                matches!(
                    normalize(&delivery("pull_request", pr(action, Value::Null))),
                    Ok(Event::PullRequest { number: 9, .. })
                ),
                "{action} starts Runs"
            );
        }
        let base = json!({ "ref": { "from": "develop" } });
        assert!(matches!(
            normalize(&delivery("pull_request", pr("edited", base))),
            Ok(Event::PullRequest { .. })
        ));
        for (action, changes) in [
            ("edited", json!({ "title": { "from": "old" } })),
            ("edited", json!({ "body": { "from": "old" } })),
            ("closed", Value::Null),
            ("label_updated", Value::Null),
            ("label_cleared", Value::Null),
            ("assigned", Value::Null),
            ("unassigned", Value::Null),
            ("milestoned", Value::Null),
            ("demilestoned", Value::Null),
            ("review_requested", Value::Null),
            ("review_request_removed", Value::Null),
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
    fn unknown_event_is_unsupported() {
        assert!(matches!(
            normalize(&delivery("fork", json!({}))),
            Err(ForgeError::UnsupportedEvent(e)) if e == "fork"
        ));
    }
}
