//! Which repositories a delivery reaches: opt-in repositories and
//! unreachable ones.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_engine::stores::*;
use scarab_testkit::{FakeForge, InMemoryDb};

use crate::triggers::webhook::{
    installation_request, multi_forge_app, multi_forge_app_with, push_body, CI_YAML, SECRET,
};

// ---------------------------------------------------------------------------
// Opt-in repositories: a GitHub installation makes its repos available, an
// admin enables the ones Scarab builds, and nothing the forge sends enables or
// re-enables one.
// ---------------------------------------------------------------------------

/// A signed `installation_repositories` delivery for installation `id`:
/// `added` and `removed` are `owner/name`.
fn installation_repositories_request(
    delivery: &str,
    id: u64,
    login: &str,
    added: &[&str],
    removed: &[&str],
) -> Request<Body> {
    let full = |repos: &[&str]| -> Vec<serde_json::Value> {
        repos
            .iter()
            .map(|r| serde_json::json!({ "full_name": r }))
            .collect()
    };
    let body = serde_json::to_vec(&serde_json::json!({
        "action": "added",
        "installation": { "id": id, "account": { "login": login } },
        "repositories_added": full(added),
        "repositories_removed": full(removed),
    }))
    .unwrap();
    let sig = scarab_forge_github::sign_hex(SECRET, &body);
    Request::builder()
        .method("POST")
        .uri("/webhooks/github")
        .header("content-type", "application/json")
        .header("x-github-event", "installation_repositories")
        .header("x-github-delivery", delivery)
        .header("x-hub-signature-256", &sig)
        .body(Body::from(body))
        .unwrap()
}

/// A signed GitHub push to `acme/app` with delivery id `delivery`.
pub(super) fn push_request(delivery: &str) -> Request<Body> {
    let body = push_body();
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

pub(super) async fn json_of(resp: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
}

/// An unauthenticated request: the app has no session store, so it acts as
/// the dev owner.
fn api(method: &str, uri: &str, body: Option<serde_json::Value>) -> Request<Body> {
    let req = Request::builder().method(method).uri(uri);
    match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap()
}

/// A push to a repo the App covers but nobody enabled is acknowledged with a
/// 2xx (so GitHub does not retry it) and starts nothing, although the repo
/// has a pipeline that matches. Once enabled, the same push starts a run.
#[tokio::test]
async fn a_push_to_a_repo_that_is_not_enabled_is_acknowledged_and_ignored() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let app = multi_forge_app(db.clone());
    let resp = app
        .clone()
        .oneshot(installation_request("optin-i1", 42, "acme", &["acme/app"]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app.clone().oneshot(push_request("optin-p1")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_of(resp).await;
    assert_eq!(body["ignored"], "repository not enabled", "{body}");
    assert!(db.active_runs().await.unwrap().is_empty(), "no run");

    let resp = app
        .clone()
        .oneshot(api(
            "POST",
            "/v1/connections/github-install-42/repos",
            Some(serde_json::json!({ "owner": "acme", "name": "app", "register_webhook": false })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app.clone().oneshot(push_request("optin-p2")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
}

/// Disabling is permanent: a repo an admin disabled is not bound again by a
/// later `installation_repositories` delivery that lists it, nor by a
/// re-sync, which lists it as available.
#[tokio::test]
async fn a_disabled_repo_stays_disabled_after_a_later_delivery() {
    use scarab_forge::ForgeConnectionStore;

    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let app = multi_forge_app_with(
        db.clone(),
        FakeForge::new()
            .with_file(".scarab/ci.yaml", CI_YAML)
            .with_accessible_repos(&[("acme", "app")]),
    );
    let app_repo = scarab_forge::RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    let resp = app
        .clone()
        .oneshot(installation_request("dis-i1", 42, "acme", &["acme/app"]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app
        .clone()
        .oneshot(api(
            "POST",
            "/v1/connections/github-install-42/repos",
            Some(serde_json::json!({ "owner": "acme", "name": "app", "register_webhook": false })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app
        .clone()
        .oneshot(api(
            "DELETE",
            "/v1/connections/github-install-42/repos/acme/app",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // GitHub sends the repo again (removed from the App and added back).
    let resp = app
        .clone()
        .oneshot(installation_repositories_request(
            "dis-r1",
            42,
            "acme",
            &["acme/app"],
            &[],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(db.resolve(&app_repo).await.unwrap().is_none());

    let resp = app
        .clone()
        .oneshot(api(
            "POST",
            "/v1/connections/github-install-42/resync",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_of(resp).await;
    assert_eq!(body["available"], serde_json::json!(["acme/app"]), "{body}");
    assert!(db.resolve(&app_repo).await.unwrap().is_none());

    // And its pushes stay ignored.
    let resp = app.clone().oneshot(push_request("dis-p1")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(db.active_runs().await.unwrap().is_empty());
}

/// Repos an older server bound on install stay bound: a later delivery that
/// adds other repos, and a re-sync, leave the existing Project where it is
/// and enable nothing new. Nothing migrates bindings away.
#[tokio::test]
async fn existing_bindings_survive_later_deliveries_and_a_resync() {
    use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};

    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    // As an older server left it: the installation's connection, and the
    // repo it bound when the App was installed.
    db.put_connection(&ForgeConnection {
        id: "github-install-42".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "github-app".into(),
        org: Some("acme".into()),
        installation_id: Some(42),
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    let web = RepoRef {
        owner: "acme".into(),
        name: "web".into(),
    };
    let api_repo = RepoRef {
        owner: "acme".into(),
        name: "api".into(),
    };
    db.bind_repo("github-install-42", &web, "acme", "web")
        .await
        .unwrap();
    let app = multi_forge_app_with(
        db.clone(),
        FakeForge::new().with_accessible_repos(&[("acme", "web"), ("acme", "api")]),
    );

    for (delivery, req) in [
        (
            "keep-i1",
            installation_request("keep-i1", 42, "acme", &["acme/web", "acme/api"]),
        ),
        (
            "keep-r1",
            installation_repositories_request("keep-r1", 42, "acme", &["acme/api"], &[]),
        ),
    ] {
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{delivery}");
        let hit = db.resolve(&web).await.unwrap().expect("still bound");
        assert_eq!(hit.connection.id, "github-install-42", "{delivery}");
        assert_eq!((hit.org.as_str(), hit.project.as_str()), ("acme", "web"));
        assert!(db.resolve(&api_repo).await.unwrap().is_none(), "{delivery}");
    }

    let resp = app
        .clone()
        .oneshot(api(
            "POST",
            "/v1/connections/github-install-42/resync",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_of(resp).await;
    assert_eq!(body["confirmed"], 1, "{body}");
    assert_eq!(body["available"], serde_json::json!(["acme/api"]), "{body}");
    assert!(db.resolve(&web).await.unwrap().is_some());
    assert!(db.resolve(&api_repo).await.unwrap().is_none());
}

// ---------------------------------------------------------------------------
// Unreachable repositories: a bound repo the installation stops covering
// keeps its Project and is marked unreachable; nothing the forge sends
// deletes it.
// ---------------------------------------------------------------------------

/// A signed `installation` delivery with `action` for installation `id`;
/// `repos` (`owner/name`) are its `repositories`, omitted when `None`.
fn installation_action_request(
    delivery: &str,
    id: u64,
    login: &str,
    action: &str,
    repos: Option<&[&str]>,
) -> Request<Body> {
    let mut body = serde_json::json!({
        "action": action,
        "installation": { "id": id, "account": { "login": login } },
    });
    if let Some(repos) = repos {
        body["repositories"] = repos
            .iter()
            .map(|r| serde_json::json!({ "full_name": r }))
            .collect();
    }
    let body = serde_json::to_vec(&body).unwrap();
    let sig = scarab_forge_github::sign_hex(SECRET, &body);
    Request::builder()
        .method("POST")
        .uri("/webhooks/github")
        .header("content-type", "application/json")
        .header("x-github-event", "installation")
        .header("x-github-delivery", delivery)
        .header("x-hub-signature-256", &sig)
        .body(Body::from(body))
        .unwrap()
}

/// The installation 42 connection of acme with `names` bound, as an admin
/// would have enabled them.
async fn seed_installation(db: &InMemoryDb, names: &[&str]) {
    use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
    db.put_connection(&ForgeConnection {
        id: "github-install-42".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "github-app".into(),
        org: Some("acme".into()),
        installation_id: Some(42),
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    for name in names {
        let r = RepoRef {
            owner: "acme".into(),
            name: (*name).into(),
        };
        db.bind_repo("github-install-42", &r, "acme", name)
            .await
            .unwrap();
    }
}

/// `acme/<name>`'s binding: (still bound?, unreachable since).
async fn reach_of(db: &InMemoryDb, name: &str) -> (bool, Option<i64>) {
    use scarab_forge::ForgeConnectionStore;
    match db
        .resolve(&scarab_forge::RepoRef {
            owner: "acme".into(),
            name: name.into(),
        })
        .await
        .unwrap()
    {
        Some(r) => (true, r.unreachable_since),
        None => (false, None),
    }
}

/// A repo removed from the App's installation keeps its binding and its
/// Project, marked unreachable since the delivery (the app's clock reads
/// 1000). The API shows the mark. Before, the removal unbound it, which
/// deleted the Project with its Environments, secrets and grants.
#[tokio::test]
async fn a_repo_removed_from_the_installation_is_marked_unreachable_and_kept() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    seed_installation(&db, &["web", "api"]).await;
    let app = multi_forge_app(db.clone());

    let resp = app
        .clone()
        .oneshot(installation_repositories_request(
            "unr-r1",
            42,
            "acme",
            &[],
            &["acme/web"],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_of(resp).await;
    assert_eq!(body["registered"]["unreachable"], 1, "{body}");

    assert_eq!(reach_of(&db, "web").await, (true, Some(1_000)));
    assert_eq!(reach_of(&db, "api").await, (true, None));

    let resp = app
        .clone()
        .oneshot(api("GET", "/v1/repos", None))
        .await
        .unwrap();
    let repos = json_of(resp).await;
    let web = repos
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["project"] == "web")
        .expect("the Project is still listed");
    assert_eq!(web["unreachable_since"], 1_000);
}

/// An `installation_repositories` delivery that adds the repo back clears
/// the mark.
#[tokio::test]
async fn a_later_added_delivery_clears_the_unreachable_mark() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    seed_installation(&db, &["web"]).await;
    let app = multi_forge_app(db.clone());

    for (delivery, added, removed) in [
        ("clr-r1", &[][..], &["acme/web"][..]),
        ("clr-r2", &["acme/web"][..], &[][..]),
    ] {
        let resp = app
            .clone()
            .oneshot(installation_repositories_request(
                delivery, 42, "acme", added, removed,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{delivery}");
    }
    assert_eq!(reach_of(&db, "web").await, (true, None));
}

/// A re-sync whose forge lists the repo clears the mark.
#[tokio::test]
async fn a_resync_that_lists_the_repo_clears_the_unreachable_mark() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    seed_installation(&db, &["web"]).await;
    let app = multi_forge_app_with(
        db.clone(),
        FakeForge::new().with_accessible_repos(&[("acme", "web")]),
    );
    let resp = app
        .clone()
        .oneshot(installation_repositories_request(
            "rsy-r1",
            42,
            "acme",
            &[],
            &["acme/web"],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(reach_of(&db, "web").await, (true, Some(1_000)));

    let resp = app
        .clone()
        .oneshot(api(
            "POST",
            "/v1/connections/github-install-42/resync",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_of(resp).await["confirmed"], 1);
    assert_eq!(reach_of(&db, "web").await, (true, None));
}

/// Uninstalling the App marks every repo bound through its connection
/// unreachable, listed in the delivery or not, and keeps them all;
/// `unsuspend` covering them clears the marks; `suspend` (which lists no
/// repositories) marks them all again.
#[tokio::test]
async fn uninstalling_or_suspending_the_app_marks_all_its_repos_unreachable() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    seed_installation(&db, &["web", "api"]).await;
    let app = multi_forge_app(db.clone());

    let resp = app
        .clone()
        .oneshot(installation_action_request(
            "gone-1",
            42,
            "acme",
            "deleted",
            Some(&["acme/web"]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(reach_of(&db, "web").await, (true, Some(1_000)));
    assert_eq!(reach_of(&db, "api").await, (true, Some(1_000)));

    let resp = app
        .clone()
        .oneshot(installation_action_request(
            "gone-2",
            42,
            "acme",
            "unsuspend",
            Some(&["acme/web", "acme/api"]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(reach_of(&db, "web").await, (true, None));
    assert_eq!(reach_of(&db, "api").await, (true, None));

    let resp = app
        .clone()
        .oneshot(installation_action_request(
            "gone-3", 42, "acme", "suspend", None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(reach_of(&db, "web").await, (true, Some(1_000)));
    assert_eq!(reach_of(&db, "api").await, (true, Some(1_000)));
}

/// A push to an unreachable repo is acknowledged with a 2xx (no retry) and
/// starts nothing, although the repo has a matching pipeline.
#[tokio::test]
async fn an_event_for_an_unreachable_repo_is_acknowledged_and_ignored() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    seed_installation(&db, &["app"]).await;
    let app = multi_forge_app(db.clone());
    let resp = app
        .clone()
        .oneshot(installation_repositories_request(
            "ign-r1",
            42,
            "acme",
            &[],
            &["acme/app"],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app.clone().oneshot(push_request("ign-p1")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_of(resp).await;
    assert_eq!(body["ignored"], "repository unreachable", "{body}");
    assert!(db.active_runs().await.unwrap().is_empty(), "no run");
}

/// A manual dispatch of an unreachable repo is refused with a 409 that says
/// why, and no run is created.
#[tokio::test]
async fn manual_dispatch_of_an_unreachable_repo_is_refused() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    seed_installation(&db, &["app"]).await;
    let app = multi_forge_app(db.clone());
    let resp = app
        .clone()
        .oneshot(installation_repositories_request(
            "dsp-r1",
            42,
            "acme",
            &[],
            &["acme/app"],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .clone()
        .oneshot(api(
            "POST",
            "/v1/repos/acme/app/dispatch",
            Some(serde_json::json!({ "ref": "refs/heads/main", "pipeline": "ci" })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let msg = String::from_utf8_lossy(&bytes);
    assert!(msg.contains("unreachable"), "{msg}");
    assert!(db.active_runs().await.unwrap().is_empty(), "no run");
}

// ---------------------------------------------------------------------------
// Enabling a repository indexes its `on: cron` schedules.
// ---------------------------------------------------------------------------

/// Enabling a repository indexes the schedules its default branch declares,
/// and enabling it again after a disable indexes them again (flow audit
/// 0.18.0 M3). A forge that cannot be read leaves the repository enabled
/// and says why in `schedules_error`.
/// Kills: an enable that indexes nothing, so a nightly Pipeline starts no
/// Run until someone pushes to the default branch.
#[tokio::test]
async fn enabling_a_repo_indexes_its_cron_schedules() {
    use scarab_engine::ScheduleStore;
    use scarab_forge::ForgeConnectionStore;
    use scarab_server::{router, AppState, LogService};
    use scarab_testkit::{FakeClock, InMemoryObjectStore, InMemorySchedules};

    const SHA: &str = "1111111111111111111111111111111111111111";
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let forge = Arc::new(
        FakeForge::new()
            .with_file(
                ".scarab/nightly.yaml",
                "on: { cron: { schedule: \"0 3 * * *\" } }\n\
                 steps: [{ id: a, image: busybox, command: [\"true\"] }]\n",
            )
            .with_commit("main", SHA),
    );
    let schedules = Arc::new(InMemorySchedules::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(
        AppState::new(db.clone(), Arc::new(FakeClock::new(1_000)), logs)
            .with_github_webhook_secret(SECRET.to_vec())
            .with_forge_connections(db.clone())
            .with_forge(forge.clone())
            .with_schedules(schedules.clone()),
    );
    let resp = app
        .clone()
        .oneshot(installation_request("cron-i1", 42, "acme", &["acme/app"]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let enable = || {
        app.clone().oneshot(api(
            "POST",
            "/v1/connections/github-install-42/repos",
            Some(serde_json::json!({ "owner": "acme", "name": "app", "register_webhook": false })),
        ))
    };
    let indexed = || async {
        schedules
            .project_schedules("acme", "app")
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.pipeline, r.schedule, r.source_sha))
            .collect::<Vec<_>>()
    };
    let nightly = vec![(
        ".scarab/nightly.yaml".to_string(),
        "0 3 * * *".to_string(),
        SHA.to_string(),
    )];

    let resp = enable().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_of(resp).await;
    assert!(body["schedules_error"].is_null(), "{body}");
    assert_eq!(indexed().await, nightly);

    // Disabled, its rows dropped (as the cron check drops an unbound
    // repository's), and enabled again: indexed again.
    let resp = app
        .clone()
        .oneshot(api(
            "DELETE",
            "/v1/connections/github-install-42/repos/acme/app",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    schedules
        .replace_project_schedules("acme", "app", "", &[])
        .await
        .unwrap();
    let resp = enable().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(indexed().await, nightly);

    // The forge cannot be read: enabled all the same, and the answer says
    // the schedules were not read.
    let resp = app
        .clone()
        .oneshot(api(
            "DELETE",
            "/v1/connections/github-install-42/repos/acme/app",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    forge.set_rate_limited(true);
    let resp = enable().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_of(resp).await;
    assert!(body["schedules_error"].is_string(), "{body}");
    let app_repo = scarab_forge::RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    assert!(db.resolve(&app_repo).await.unwrap().is_some());
}

/// A push to the default branch indexed while an enable reads the Pipeline
/// files at the older head is not overwritten by the enable (review, flow
/// audit 0.18.0): the enable writes only while the branch still points where
/// it read, and otherwise reads again at the new head.
/// Kills: an enable that writes the older head's index over the newer push's,
/// so a schedule the push added never fires.
#[tokio::test]
async fn an_enable_does_not_overwrite_a_newer_pushs_schedule_index() {
    use scarab_engine::ScheduleStore;
    use scarab_server::{router, AppState, LogService};
    use scarab_testkit::{FakeClock, InMemoryObjectStore, InMemorySchedules};

    const OLD: &str = "1111111111111111111111111111111111111111";
    const NEW: &str = "3333333333333333333333333333333333333333";
    const NIGHTLY: &str = "on: { cron: { schedule: \"0 3 * * *\" } }\n\
                           steps: [{ id: a, image: busybox, command: [\"true\"] }]\n";
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let forge = Arc::new(FakeForge::new().with_commit("main", OLD));
    forge.put_tree_at(OLD, &[(".scarab/ci.yaml", CI_YAML)]);
    forge.put_tree_at(
        NEW,
        &[
            (".scarab/ci.yaml", CI_YAML),
            (".scarab/nightly.yaml", NIGHTLY),
        ],
    );
    let schedules = Arc::new(InMemorySchedules::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(
        AppState::new(db.clone(), Arc::new(FakeClock::new(1_000)), logs)
            .with_github_webhook_secret(SECRET.to_vec())
            .with_forge_connections(db.clone())
            .with_forge(forge.clone())
            .with_schedules(schedules.clone()),
    );
    let resp = app
        .clone()
        .oneshot(installation_request(
            "cron-race-i1",
            42,
            "acme",
            &["acme/app"],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // The enable stops while it lists the Pipeline files at OLD.
    let gate = forge.hold_next_dir_listing();
    let enable = tokio::spawn(app.clone().oneshot(api(
        "POST",
        "/v1/connections/github-install-42/repos",
        Some(serde_json::json!({ "owner": "acme", "name": "app", "register_webhook": false })),
    )));
    gate.entered().await;
    // Meanwhile NEW is pushed and its push indexes the nightly schedule.
    forge.set_commit("main", NEW);
    let repo = scarab_forge::RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    let pushed = scarab_server::schedules::entries_from_files(
        &repo,
        NEW,
        &[(".scarab/nightly.yaml".to_string(), NIGHTLY.to_string())],
        scarab_engine::Timestamp(1_000),
    );
    schedules
        .replace_project_schedules("acme", "app", NEW, &pushed)
        .await
        .unwrap();
    gate.release();
    let resp = enable.await.unwrap().unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_of(resp).await;
    assert!(body["schedules_error"].is_null(), "{body}");

    let rows: Vec<_> = schedules
        .project_schedules("acme", "app")
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.pipeline, r.source_sha))
        .collect();
    assert_eq!(
        rows,
        vec![(".scarab/nightly.yaml".to_string(), NEW.to_string())]
    );
}

/// On GitHub the enable answer says what is known of the webhook (flow
/// audit 0.18.0 L8): the server App's webhook, which delivered the
/// installation event, is confirmed; a token connection has no webhook
/// Scarab manages, so `webhook_registered` is false.
/// Kills: `webhook_registered: true` for a repository whose webhook nobody
/// registered or saw.
#[tokio::test]
async fn enabling_a_github_repo_says_what_is_known_of_its_webhook() {
    use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind};

    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let app = multi_forge_app(db.clone());
    let resp = app
        .clone()
        .oneshot(installation_request("hook-i1", 42, "acme", &["acme/app"]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app
        .clone()
        .oneshot(api(
            "POST",
            "/v1/connections/github-install-42/repos",
            Some(serde_json::json!({ "owner": "acme", "name": "app" })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_of(resp).await;
    assert_eq!(body["webhook"], "github_app", "{body}");
    assert_eq!(body["webhook_registered"], true, "{body}");
    assert!(body["webhook_error"].is_null(), "{body}");

    db.put_connection(&ForgeConnection {
        id: "globex-token".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "globex-token-credential".into(),
        org: Some("globex".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    let resp = app
        .clone()
        .oneshot(api(
            "POST",
            "/v1/connections/globex-token/repos",
            Some(serde_json::json!({ "owner": "globex", "name": "site" })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_of(resp).await;
    assert_eq!(body["webhook"], "github_token", "{body}");
    assert_eq!(body["webhook_registered"], false, "{body}");
    assert!(body["webhook_error"].is_null(), "{body}");
}
