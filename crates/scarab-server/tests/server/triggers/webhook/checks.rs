//! The check a Pipeline that does not become a Run still posts.

use scarab_project::EnvironmentGovernanceChange;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_engine::stores::*;
use scarab_forge::ForgePort;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, FakeForge, InMemoryDb, InMemoryObjectStore};

use crate::triggers::webhook::repos::{json_of, push_request};
use crate::triggers::webhook::{enable_app, forgejo_request, CI_YAML, SECRET};

// ---------------------------------------------------------------------------
// A Pipeline that does not become a Run still posts its check (git-bug
// e5089fd, 2a680c8)
// ---------------------------------------------------------------------------

/// A Pipeline named `checks` that runs on push and does not compile: its one
/// Step needs a Step that is not there.
pub(super) const BROKEN_YAML: &str = r#"
name: checks
on:
  push: {}
steps:
  - { id: build, image: busybox, command: ["true"], needs: [ghost] }
"#;

/// A Pipeline whose push trigger's `when:` compiles but cannot be decided:
/// the event has no field `nope`.
pub(super) const UNDECIDABLE_WHEN_YAML: &str = r#"
on:
  push:
    when: 'event.nope == "x"'
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

/// [`multi_forge_app`] over a forge the test keeps, to drain its statuses.
pub(super) fn multi_forge_app_arc(db: Arc<InMemoryDb>, forge: Arc<FakeForge>) -> axum::Router {
    router(multi_forge_state(db, forge))
}

/// The state [`multi_forge_app_arc`] serves, for a test that also needs it.
pub(super) fn multi_forge_state(db: Arc<InMemoryDb>, forge: Arc<FakeForge>) -> AppState {
    let clock = Arc::new(FakeClock::new(1_000));
    let store = Arc::new(InMemoryObjectStore::new());
    let logs = Arc::new(LogService::new(store, db.clone()));
    let forge: Arc<dyn ForgePort> = forge;
    AppState::new(db.clone(), clock, logs)
        .with_github_webhook_secret(SECRET.to_vec())
        .with_forgejo_webhook_secret(b"forgejo-secret".to_vec())
        .with_forge_connections(db)
        .with_forge(forge)
}

/// Post every queued commit status the way the server's tick does, and
/// return every status on the pushed commit (`abc123`) so far.
pub(super) async fn statuses_on_push(
    forge: &FakeForge,
    db: &InMemoryDb,
) -> Vec<scarab_forge::Status> {
    scarab_server::drain_forge_statuses(
        forge,
        &scarab_testkit::InMemoryIdentities::new(),
        db,
        "test",
        100,
        0,
        "https://scarab.example/",
    )
    .await
    .expect("drain");
    forge.statuses_on("abc123")
}

/// The one `failure` the broken `checks` Pipeline posts: under the context
/// its Runs post under, with its first diagnostic, linking to the repository
/// page that lists the refused Run.
fn assert_compile_failure_status(statuses: &[scarab_forge::Status]) {
    assert_eq!(statuses.len(), 1, "{statuses:?}");
    let status = &statuses[0];
    assert_eq!(status.context, "scarab/checks");
    assert_eq!(status.state, scarab_forge::StatusState::Failure);
    assert_eq!(status.target_url, "https://scarab.example/acme/app");
    let description = status.description.as_deref().unwrap_or_default();
    assert!(
        description.contains("needs unknown step `ghost`"),
        "{description}"
    );
    assert!(
        description.chars().count() <= scarab_forge::STATUS_DESCRIPTION_MAX,
        "{description}"
    );
}

/// git-bug e5089fd: a GitHub push whose Pipeline does not compile creates no
/// Run, so no Run posts its check, and a required check waited for good.
/// The refusal posts it, `failure`, once: a replay of the delivery queues
/// nothing new.
#[tokio::test]
async fn a_github_push_whose_pipeline_does_not_compile_fails_its_check_once() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(FakeForge::new().with_file(".scarab/checks.yaml", BROKEN_YAML));
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    let resp = app
        .clone()
        .oneshot(push_request("gh-broken-1"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "refused, listed in the body");
    assert!(db.active_runs().await.unwrap().is_empty());
    assert_compile_failure_status(&statuses_on_push(&forge, &db).await);

    let resp = app
        .clone()
        .oneshot(push_request("gh-broken-1"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "a replay is acknowledged");
    assert_compile_failure_status(&statuses_on_push(&forge, &db).await);
}

/// The same through the Forgejo endpoint.
#[tokio::test]
async fn a_forgejo_push_whose_pipeline_does_not_compile_fails_its_check_once() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::Forgejo).await;
    let forge = Arc::new(FakeForge::new().with_file(".scarab/checks.yaml", BROKEN_YAML));
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    let body = serde_json::to_vec(&serde_json::json!({
        "ref": "refs/heads/main",
        "after": "abc123",
        "repository": { "name": "app", "owner": { "username": "acme" } }
    }))
    .unwrap();
    let sig = scarab_forge_forgejo::sign_hex(b"forgejo-secret", &body);

    let resp = app
        .clone()
        .oneshot(forgejo_request("push", "fj-broken-1", &body, &sig))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "refused, listed in the body");
    assert!(db.active_runs().await.unwrap().is_empty());
    assert_compile_failure_status(&statuses_on_push(&forge, &db).await);

    let resp = app
        .clone()
        .oneshot(forgejo_request("push", "fj-broken-1", &body, &sig))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "a replay is acknowledged");
    assert_compile_failure_status(&statuses_on_push(&forge, &db).await);
}

/// A Pipeline file whose Step sets `env:` as a map, which the Pipeline
/// schema reads as a list: the file does not parse.
const ENV_MAP_YAML: &str = r#"
name: checks
on:
  push: {}
steps:
  - id: build
    image: busybox
    command: ["true"]
    env: { FOO: bar }
"#;

/// git-bug 2233e9c: a pushed Pipeline file that does not parse (the dg1
/// report: a Step's `env:` as a map) starts no Run, and its error reaches
/// the author in two places: the refused Run on the repository's Runs
/// page, with the parser's error, and a `failure` check on the commit that
/// names it and links to that page. The server log line names it too,
/// which no test here reads.
#[tokio::test]
async fn a_pushed_pipeline_that_does_not_parse_is_refused_with_its_error() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(FakeForge::new().with_file(".scarab/checks.yaml", ENV_MAP_YAML));
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    let resp = app.oneshot(push_request("gh-env-map-1")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "refused, listed in the body");
    assert!(db.active_runs().await.unwrap().is_empty());

    let rows = db.refused_runs_for_tenant("acme", "app", 10).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].pipeline, ".scarab/checks.yaml");
    assert_eq!(rows[0].reason_kind, "compile");
    // The parser's error names the field, the shape it wanted and the line.
    let errors = rows[0].errors.to_string();
    for part in ["steps[0].env", "expected sequence start", "line 9"] {
        assert!(errors.contains(part), "{part}: {errors}");
    }

    let statuses = statuses_on_push(&forge, &db).await;
    assert_eq!(statuses.len(), 1, "{statuses:?}");
    assert_eq!(statuses[0].context, "scarab/checks");
    assert_eq!(statuses[0].state, scarab_forge::StatusState::Failure);
    assert_eq!(statuses[0].target_url, "https://scarab.example/acme/app");
    let description = statuses[0].description.as_deref().unwrap_or_default();
    for part in ["steps[0].env", "expected sequence start"] {
        assert!(description.contains(part), "{part}: {statuses:?}");
    }
}

/// git-bug 2a680c8: a `when:` that cannot be decided in the first Pipeline
/// file stopped the delivery, so the second file, whose trigger matches,
/// never ran. Now the first is refused on its own (recorded, named in the
/// body, its check failed) and the second starts its Run.
#[tokio::test]
async fn an_undecidable_when_refuses_its_pipeline_and_the_next_file_still_runs() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(
        FakeForge::new()
            .with_file(".scarab/a.yaml", UNDECIDABLE_WHEN_YAML)
            .with_file(".scarab/b.yaml", CI_YAML),
    );
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    let resp = app.oneshot(push_request("gh-when-1")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let v = json_of(resp).await;
    assert_eq!(v["run_ids"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
    let refused = v["refused"].as_array().expect("refused listed");
    assert_eq!(refused.len(), 1, "{v}");
    assert_eq!(refused[0]["pipeline"], ".scarab/a.yaml");
    assert!(
        refused[0]["reason"]
            .as_str()
            .unwrap()
            .contains("`when:` of its `push` trigger could not be decided"),
        "{v}"
    );

    let rows = db.refused_runs_for_tenant("acme", "app", 10).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].pipeline, ".scarab/a.yaml");
    assert_eq!(rows[0].reason_kind, "when");

    let failed: Vec<_> = statuses_on_push(&forge, &db)
        .await
        .into_iter()
        .filter(|s| s.state == scarab_forge::StatusState::Failure)
        .collect();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].context, "scarab/a");
    assert_eq!(failed[0].target_url, "https://scarab.example/acme/app");
    assert!(
        failed[0]
            .description
            .as_deref()
            .unwrap_or_default()
            .starts_with(".scarab/a.yaml: "),
        "{failed:?}"
    );
}

/// A Pipeline file that does not compile refuses its own Pipeline, and the
/// CI Pipeline beside it runs (flow audit 0.14.0 M5; before, nothing ran and
/// the CI check failed as not run). The broken `checks` fails its check with
/// its diagnostic. A replay of the delivery starts nothing and posts
/// nothing new.
#[tokio::test]
async fn a_broken_pipeline_fails_only_its_own_check_once() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(
        FakeForge::new()
            .with_file(".scarab/a.yaml", CI_YAML)
            .with_file(".scarab/b.yaml", BROKEN_YAML),
    );
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    // The delivery, then its replay.
    for expected in [StatusCode::ACCEPTED, StatusCode::OK] {
        let resp = app.clone().oneshot(push_request("gh-two-1")).await.unwrap();
        assert_eq!(resp.status(), expected);
        assert_eq!(db.active_runs().await.unwrap().len(), 1, "the CI Run");

        let failed: Vec<_> = statuses_on_push(&forge, &db)
            .await
            .into_iter()
            .filter(|s| s.state == scarab_forge::StatusState::Failure)
            .collect();
        assert_eq!(failed.len(), 1, "posted once: {failed:?}");
        assert_eq!(failed[0].context, "scarab/checks");
        assert_eq!(failed[0].target_url, "https://scarab.example/acme/app");
        assert!(
            failed[0]
                .description
                .as_deref()
                .unwrap_or_default()
                .contains("needs unknown step `ghost`"),
            "{failed:?}"
        );
    }
}

/// A Pipeline whose Step reads secrets with no `environment:` to give them:
/// a compile error since 0.14.0.
const SECRETS_NO_ENV_YAML: &str = r#"
name: release
on:
  push: {}
steps:
  - { id: ship, image: busybox, command: ["true"], secrets: [TOKEN] }
"#;

/// Flow audit 0.14.0 M5: one old file with a `secrets:` Step and no
/// `environment:` stopped every Pipeline of the repository on a push. A file
/// that does not compile refuses its own Pipeline: the delivery names it
/// under `refused` with its diagnostic, its check fails, and the CI
/// Pipeline beside it starts its Run.
#[tokio::test]
async fn a_file_with_secrets_and_no_environment_refuses_only_its_own_pipeline() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(
        FakeForge::new()
            .with_file(".scarab/ci.yaml", CI_YAML)
            .with_file(".scarab/release.yaml", SECRETS_NO_ENV_YAML),
    );
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    let resp = app.oneshot(push_request("gh-m5-1")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let v = json_of(resp).await;
    assert_eq!(v["run_ids"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
    let refused = v["refused"].as_array().expect("refused listed");
    assert_eq!(refused.len(), 1, "{v}");
    assert_eq!(refused[0]["pipeline"], ".scarab/release.yaml");
    assert!(
        refused[0]["reason"]
            .as_str()
            .unwrap()
            .contains("names no `environment:`"),
        "{v}"
    );
    assert_eq!(failed_contexts(&forge, &db).await, ["scarab/release"]);
}

/// A Pipeline kept to `main` by its trigger's `when:`.
const MAIN_ONLY_YAML: &str = r#"
name: release
on:
  push:
    when: "event.branch == 'main'"
steps:
  - { id: ship, image: busybox, command: ["true"] }
"#;

/// A signed GitHub push of `abc123` to `git_ref` with delivery id `delivery`.
fn push_request_to(delivery: &str, git_ref: &str) -> Request<Body> {
    let body = serde_json::to_vec(&serde_json::json!({
        "ref": git_ref,
        "after": "abc123",
        "repository": { "name": "app", "owner": { "login": "acme" } }
    }))
    .unwrap();
    let sig = scarab_forge_github::sign_hex(SECRET, &body);
    Request::builder()
        .method("POST")
        .uri("/webhooks/github")
        .header("content-type", "application/json")
        .header("x-github-event", "push")
        .header("x-github-delivery", delivery)
        .header("x-hub-signature-256", &sig)
        .body(Body::from(body))
        .unwrap()
}

/// The contexts of the `failure` statuses on the pushed commit, sorted.
async fn failed_contexts(forge: &FakeForge, db: &InMemoryDb) -> Vec<String> {
    let mut contexts: Vec<String> = statuses_on_push(forge, db)
        .await
        .into_iter()
        .filter(|s| s.state == scarab_forge::StatusState::Failure)
        .map(|s| s.context)
        .collect();
    contexts.sort();
    contexts
}

/// A broken file, a Pipeline for every push and one kept to `main`.
fn broken_ci_and_release() -> Arc<FakeForge> {
    Arc::new(
        FakeForge::new()
            .with_file(".scarab/broken.yaml", BROKEN_YAML)
            .with_file(".scarab/ci.yaml", CI_YAML)
            .with_file(".scarab/release.yaml", MAIN_ONLY_YAML),
    )
}

/// REV-m9, since flow audit 0.14.0 M5: a broken file refuses only itself.
/// A push to a feature branch fails the broken file's check and runs the CI
/// Pipeline; the Pipeline kept to `main` by its `when:` does not match and
/// posts nothing.
#[tokio::test]
async fn a_broken_file_fails_only_its_own_check_on_a_feature_branch() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = broken_ci_and_release();
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    let resp = app
        .oneshot(push_request_to("gh-feature-1", "refs/heads/feature"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert_eq!(db.active_runs().await.unwrap().len(), 1, "the CI Run");
    assert_eq!(failed_contexts(&forge, &db).await, ["scarab/checks"]);
    assert!(
        forge
            .statuses_on("abc123")
            .iter()
            .all(|s| s.context != "scarab/release"),
        "the main-only Pipeline posts nothing"
    );
}

/// The same files pushed to `main`: CI and the release both run, and only
/// the broken file's check fails.
#[tokio::test]
async fn a_broken_file_on_main_leaves_every_matching_pipeline_to_run() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = broken_ci_and_release();
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    let resp = app
        .oneshot(push_request_to("gh-main-1", "refs/heads/main"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert_eq!(
        db.active_runs().await.unwrap().len(),
        2,
        "CI and the release"
    );
    assert_eq!(failed_contexts(&forge, &db).await, ["scarab/checks"]);
}

/// A Pipeline whose trigger `when:` cannot be decided is refused on its own
/// beside a broken file: each fails its own check (fail closed).
#[tokio::test]
async fn an_undecidable_when_in_a_broken_delivery_still_fails_its_check() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let forge = Arc::new(
        FakeForge::new()
            .with_file(".scarab/a.yaml", UNDECIDABLE_WHEN_YAML)
            .with_file(".scarab/broken.yaml", BROKEN_YAML),
    );
    let app = multi_forge_app_arc(db.clone(), forge.clone());

    let resp = app.oneshot(push_request("gh-undecided-1")).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "both refused, listed in the body"
    );
    assert_eq!(
        failed_contexts(&forge, &db).await,
        ["scarab/a", "scarab/checks"]
    );
}

/// A deploy Pipeline into `prod`, with the approval gate an Environment
/// deploy carries.
pub(super) const DEPLOY_YAML: &str = r#"
name: deploy
on:
  push: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], needs: [approve] }
"#;

/// REV-m10: a refusal is posted on every event refused, not once per
/// commit. `prod` does not admit `app`: the first push fails the deploy
/// check. An admin admits `app`, a second delivery on the same commit starts
/// a Run, and the Run's `success` is posted under that context (here
/// straight to the forge, as the status drain posts it when the Run
/// succeeds). The admin takes `app` out again and a third delivery is
/// refused for the same reason: its `failure` is posted again, so the check
/// does not keep the earlier Run's `success`.
#[tokio::test]
async fn a_refusal_after_a_later_success_on_the_same_commit_is_posted_again() {
    use scarab_project::{
        EnvironmentGovernanceStore, EnvironmentProjectEligibility, NewEnvironmentProjectEligibility,
    };
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    enable_app(&db, scarab_forge::ForgeKind::GitHub).await;
    let checkout_only = EnvironmentProjectEligibility::Projects(vec!["checkout".into()]);
    let governance = Arc::new(
        scarab_testkit::InMemoryEnvironmentGovernance::new().with_environment(
            "acme",
            "prod",
            checkout_only.clone(),
        ),
    );
    let forge = Arc::new(FakeForge::new().with_file(".scarab/deploy.yaml", DEPLOY_YAML));
    let store = Arc::new(InMemoryObjectStore::new());
    let logs = Arc::new(LogService::new(store, db.clone()));
    let forge_port: Arc<dyn ForgePort> = forge.clone();
    let app = router(
        AppState::new(db.clone(), Arc::new(FakeClock::new(1_000)), logs)
            .with_github_webhook_secret(SECRET.to_vec())
            .with_forge_connections(db.clone())
            .with_environment_governance(governance.clone())
            .with_forge(forge_port),
    );
    // The last status posted under the deploy Pipeline's context.
    let deploy_check = || async {
        statuses_on_push(&forge, &db)
            .await
            .into_iter()
            .filter(|s| s.context == "scarab/deploy")
            .next_back()
            .expect("a deploy status")
    };
    let set = |eligibility: EnvironmentProjectEligibility| {
        let governance = governance.clone();
        async move {
            governance
                .change_environment_governance(
                    EnvironmentGovernanceChange::Eligibility {
                        org: "acme",
                        environment: "prod",
                        eligibility: &NewEnvironmentProjectEligibility::parse(eligibility.clone())
                            .unwrap(),
                        expected: None,
                    },
                    "admin",
                    2_000,
                )
                .await
                .expect("eligibility")
        }
    };

    let resp = app.clone().oneshot(push_request("gh-env-1")).await.unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    let refused = deploy_check().await;
    assert_eq!(refused.state, scarab_forge::StatusState::Failure);

    set(EnvironmentProjectEligibility::AllProjects).await;
    let resp = app.clone().oneshot(push_request("gh-env-2")).await.unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    assert_eq!(db.active_runs().await.unwrap().len(), 1, "the deploy ran");
    let app_repo = scarab_forge::RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    forge
        .set_status(
            &app_repo,
            &scarab_forge::Commit {
                sha: "abc123".into(),
                message: String::new(),
            },
            scarab_forge::Status {
                context: "scarab/deploy".into(),
                state: scarab_forge::StatusState::Success,
                target_url: "https://scarab.example/acme/app/runs/1".into(),
                description: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        deploy_check().await.state,
        scarab_forge::StatusState::Success
    );

    set(checkout_only).await;
    let resp = app.clone().oneshot(push_request("gh-env-3")).await.unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    let again = deploy_check().await;
    assert_eq!(again.state, scarab_forge::StatusState::Failure);
    assert_eq!(again.description, refused.description);
}
