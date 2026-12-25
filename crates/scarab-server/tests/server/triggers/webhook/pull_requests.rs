//! Which pull request actions and pushes start Runs.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_engine::stores::*;
use scarab_engine::RunId;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, FakeForge, InMemoryDb, InMemoryObjectStore};

use crate::triggers::webhook::checks::{multi_forge_app_arc, multi_forge_state, statuses_on_push};
use crate::triggers::webhook::repos::json_of;
use crate::triggers::webhook::{
    enable_app, forgejo_request, multi_forge_app_with, webhook_request, SECRET,
};

// ---------------------------------------------------------------------------
// pull_request actions: only code-changing ones start Runs
// ---------------------------------------------------------------------------

/// A Pipeline that runs on pull requests only, like a `push: true` image
/// build gated to PRs.
const PR_ONLY_YAML: &str = r#"
on:
  pull_request: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

const PR_HEAD: &str = "feedface";

/// Both forge endpoints over `forge`, which the test keeps to read the
/// statuses Scarab posted.
fn pr_app(db: Arc<InMemoryDb>, forge: Arc<FakeForge>) -> axum::Router {
    let clock = Arc::new(FakeClock::new(1_000));
    let store = Arc::new(InMemoryObjectStore::new());
    let logs = Arc::new(LogService::new(store, db.clone()));
    router(
        AppState::new(db.clone(), clock, logs)
            .with_github_webhook_secret(SECRET.to_vec())
            .with_forgejo_webhook_secret(b"forgejo-secret".to_vec())
            .with_forge_connections(db)
            .with_forge(forge),
    )
}

fn pr_payload(action: &str, changes: serde_json::Value, merged: bool) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "action": action,
        "number": 7,
        "changes": changes,
        "pull_request": {
            "number": 7,
            "state": if action == "closed" { "closed" } else { "open" },
            "merged": merged,
            "title": "feat: the widget",
            "base": { "ref": "main" },
            "head": { "sha": PR_HEAD, "ref": "feat/widget", "repo": { "full_name": "acme/app" } }
        },
        "repository": { "name": "app", "owner": { "login": "acme" }, "full_name": "acme/app" },
        "sender": { "login": "octocat" }
    }))
    .unwrap()
}

fn github_pr_request(delivery: &str, body: &[u8]) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/webhooks/github")
        .header("content-type", "application/json")
        .header("x-github-event", "pull_request")
        .header("x-github-delivery", delivery)
        .header(
            "x-hub-signature-256",
            scarab_forge_github::sign_hex(SECRET, body),
        )
        .body(Body::from(body.to_vec()))
        .unwrap()
}

/// git-bug 952b9d8, through the webhook: a fork's pull request whose Pipeline
/// names an operator profile with a ServiceAccount. It is decided once: no
/// Run is created, the refused Run is listed, the check fails instead of
/// waiting for good, and nothing says what the profile gives.
/// Kills: the refusal leaving the pull request's required check absent, and
/// answering an error the forge sends the delivery again for.
#[tokio::test]
async fn a_forks_pull_request_that_names_a_refused_profile_fails_its_check() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let yaml = "on: { pull_request: {} }\nsteps:\n  \
                - { id: ship, image: busybox, placement_profiles: [deployer] }\n";
    let forge = Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", yaml));
    let placement = serde_json::from_value(serde_json::json!({ "profiles": [
        { "name": "deployer", "k8s": { "spec": { "serviceAccountName": "prod-sa" } } }
    ] }))
    .unwrap();
    let app = router(multi_forge_state(db.clone(), forge.clone()).with_placement(placement));

    let mut body: serde_json::Value =
        serde_json::from_slice(&pr_payload("opened", serde_json::Value::Null, false)).unwrap();
    body["pull_request"]["head"]["repo"]["full_name"] = "mallory/app".into();
    let body = serde_json::to_vec(&body).unwrap();
    let resp = app
        .oneshot(github_pr_request("gh-fork-profile-1", &body))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let answer = json_of(resp).await;
    assert_eq!(answer["refused"][0]["pipeline"], ".scarab/ci.yaml");
    let answer = answer["refused"].to_string();
    assert!(
        answer.contains("`deployer`") && !answer.contains("prod-sa"),
        "{answer}"
    );

    statuses_on_push(&forge, &db).await;
    let last = forge.statuses_on(PR_HEAD).pop().expect("a status");
    assert_eq!(
        (last.context.as_str(), last.state),
        ("scarab/ci", scarab_forge::StatusState::Failure)
    );
    assert!(db.list_runs(10).await.unwrap().is_empty(), "no Run");
    let rows = db.refused_runs_for_tenant("acme", "app", 10).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].reason_kind, "step_privileges");
    assert!(!rows[0].message.contains("prod-sa"), "{}", rows[0].message);
}

/// Closing or merging a pull request re-ran its `pull_request` Pipelines,
/// and a build Pipeline pushed its images again (reported on 0.6.1). Such a
/// delivery is acknowledged with the reason and starts nothing: no Run, no
/// commit status, no refused Run. New commits, a reopen and a base branch
/// change still start Runs.
#[tokio::test]
async fn a_closed_or_merged_pull_request_starts_no_run_and_posts_no_status() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(
        FakeForge::new()
            .with_file(".scarab/ci.yaml", PR_ONLY_YAML)
            .with_commit("refs/heads/feat/widget", PR_HEAD),
    );
    let app = pr_app(db.clone(), forge.clone());

    let none = serde_json::Value::Null;
    let ignored = [
        ("closed", none.clone(), false),
        ("closed", none.clone(), true),
        ("labeled", none.clone(), false),
        ("ready_for_review", none.clone(), false),
        (
            "edited",
            serde_json::json!({ "title": { "from": "old" } }),
            false,
        ),
    ];
    for (i, (action, changes, merged)) in ignored.iter().enumerate() {
        let body = pr_payload(action, changes.clone(), *merged);
        let resp = app
            .clone()
            .oneshot(github_pr_request(&format!("ign-{i}"), &body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{action}");
        let reply = json_of(resp).await;
        assert!(
            reply["ignored"]
                .as_str()
                .is_some_and(|s| s.contains(action)),
            "{action} (merged {merged}) is ignored with its reason: {reply}"
        );
    }
    assert!(db.active_runs().await.unwrap().is_empty(), "no Run");
    assert!(forge.statuses().is_empty(), "no commit status");
    assert!(
        db.refused_runs_for_tenant("acme", "app", 10)
            .await
            .unwrap()
            .is_empty(),
        "no refused Run"
    );

    let base = serde_json::json!({ "base": { "ref": { "from": "develop" } } });
    let started = [
        ("synchronize", none.clone()),
        ("reopened", none.clone()),
        ("edited", base),
    ];
    for (i, (action, changes)) in started.iter().enumerate() {
        let body = pr_payload(action, changes.clone(), false);
        let resp = app
            .clone()
            .oneshot(github_pr_request(&format!("run-{i}"), &body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED, "{action} starts a Run");
        assert_eq!(db.active_runs().await.unwrap().len(), i + 1, "{action}");
    }
}

/// Forgejo sends new commits as `synchronized` and labels as
/// `label_updated`, under the same `pull_request` event.
#[tokio::test]
async fn forgejo_pull_request_actions_start_runs_only_for_new_code() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::Forgejo).await;
    let forge = Arc::new(
        FakeForge::new()
            .with_file(".scarab/ci.yaml", PR_ONLY_YAML)
            .with_commit("refs/heads/feat/widget", PR_HEAD),
    );
    let app = pr_app(db.clone(), forge.clone());
    let send = |delivery: &str, body: Vec<u8>| {
        let sig = scarab_forge_forgejo::sign_hex(b"forgejo-secret", &body);
        app.clone()
            .oneshot(forgejo_request("pull_request", delivery, &body, &sig))
    };

    let none = serde_json::Value::Null;
    for (i, (action, merged)) in [
        ("closed", true),
        ("closed", false),
        ("label_updated", false),
    ]
    .into_iter()
    .enumerate()
    {
        let resp = send(
            &format!("fj-ign-{i}"),
            pr_payload(action, none.clone(), merged),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{action}");
        let reply = json_of(resp).await;
        assert!(
            reply["ignored"]
                .as_str()
                .is_some_and(|s| s.contains(action)),
            "{action}: {reply}"
        );
    }
    assert!(db.active_runs().await.unwrap().is_empty(), "no Run");
    assert!(forge.statuses().is_empty(), "no commit status");

    let resp = send("fj-sync", pr_payload("synchronized", none, false))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
}

/// Runs only when something under `infra/` changed.
pub(super) const INFRA_ONLY_YAML: &str = r#"
on:
  push:
    when: 'event.changed_paths.exists(p, p.startsWith("infra/"))'
steps:
  - { id: plan, image: busybox, command: ["true"] }
"#;

/// The `note` lines in a Run's event log.
pub(super) async fn run_notes(db: &InMemoryDb, run: &RunId) -> Vec<String> {
    db.events(run)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.kind {
            scarab_engine::EventPayload::Raw(v) => v["note"].as_str().map(str::to_string),
            _ => None,
        })
        .collect()
}

/// git-bug 0354b5a (ADR-0081): GitHub's push payload does not list a file
/// changed only in a merge's conflict resolution (`infra/main.tf` here). The
/// compare answer for the payload's own `before` and `after` does, so the
/// Pipeline filtered on `infra/` starts. Built from the payload's commit
/// lists, the paths would be known and miss `infra/`, and no Run would start.
#[tokio::test]
async fn a_push_whose_merge_resolution_touches_the_filter_starts_the_run() {
    let body = include_bytes!("../../../../../scarab-forge-github/tests/fixtures/push_merge.json");
    let payload: serde_json::Value = serde_json::from_slice(body).unwrap();
    let id = |k: &str| payload[k].as_str().unwrap().to_string();
    let forge = Arc::new(FakeForge::new().with_file(".scarab/infra.yaml", INFRA_ONLY_YAML));
    forge.set_push_paths(
        &id("before"),
        &id("after"),
        scarab_forge::ChangedPaths::from_paths(
            ["conf/app.yaml", "infra/main.tf", "side/feature.txt"].map(String::from),
        ),
    );
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    let sig = scarab_forge_github::sign_hex(SECRET, body);
    let resp = app
        .oneshot(webhook_request("push", body, &sig))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let runs = db.active_runs().await.unwrap();
    assert_eq!(runs.len(), 1);
    assert!(
        run_notes(&db, &runs[0]).await.is_empty(),
        "the filter was applied"
    );
    assert_eq!(forge.push_paths_calls(), 1);
}

/// git-bug 63dbeee (ADR-0081): Forgejo's push payload does not say a push
/// was forced, and its commits are only the new ones. The compare answer
/// says the old head is not an ancestor: the paths are unknown, the
/// Pipeline filtered on `infra/` starts, and its log says it was a forced
/// push. Built from the payload, the paths would be known, miss `infra/`,
/// and no Run would start.
#[tokio::test]
async fn a_forced_forgejo_push_starts_the_run_with_the_forced_note() {
    let before = "6113728f27ae82c7b1a177c8d03f9e96e0adf246";
    let after = "0d1a26e67d8f5eaf1f6ba5c57fc3c7d91ac0fd1c";
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::Forgejo).await;
    let forge = FakeForge::new().with_file(".scarab/infra.yaml", INFRA_ONLY_YAML);
    forge.set_push_paths(
        before,
        after,
        scarab_forge::ChangedPaths::Unknown(scarab_forge::PathsUnknown::Forced),
    );
    let app = multi_forge_app_with(db.clone(), forge);

    let body = serde_json::to_vec(&serde_json::json!({
        "ref": "refs/heads/main",
        "before": before,
        "after": after,
        "total_commits": 1,
        "commits": [{ "id": after, "added": ["README.md"], "removed": [], "modified": [] }],
        "repository": { "name": "app", "owner": { "username": "acme" } }
    }))
    .unwrap();
    let sig = scarab_forge_forgejo::sign_hex(b"forgejo-secret", &body);
    let resp = app
        .oneshot(forgejo_request("push", "fj-forced", &body, &sig))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let runs = db.active_runs().await.unwrap();
    assert_eq!(runs.len(), 1);
    let notes = run_notes(&db, &runs[0]).await;
    assert_eq!(notes.len(), 1);
    assert!(
        notes[0].contains(&scarab_forge::PathsUnknown::Forced.reason()),
        "{notes:?}"
    );
}
