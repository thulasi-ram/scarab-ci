//! A Project's overlay and privilege grant are matched by its name ignoring
//! ASCII case, as Environment eligibility is, and are refused for a name
//! that is no Project of the org (flow audit B16, 0364456). Real router,
//! real Postgres, a real forge registry binding `acme/Web-API`.
//!
//! Before the fix a grant typed `web-api` answered 200 and never applied
//! to `Web-API`'s Runs (fails closed), and an overlay typed `web-api` was
//! shown with its stricter rules while no Run of `Web-API` read it (fails
//! open). Every read below goes through `deploy_governance` /
//! `project_environment_governance`, the calls admission, the gate release
//! and the secret executor make with the Run's Project name.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use crate::common::fresh_pg;
use scarab_db_postgres::PostgresDb;
use scarab_engine::Db;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_project::EnvironmentGovernanceStore;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, InMemoryObjectStore};

fn app(pg: Arc<PostgresDb>) -> axum::Router {
    let db: Arc<dyn Db> = pg.clone();
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    router(
        AppState::new(db, Arc::new(FakeClock::new(1_000)), logs)
            .with_org_environments(pg.clone())
            .with_environment_governance(pg.clone())
            .with_forge_connections(pg),
    )
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// `acme/Web-API` enabled (its Project spelled as the forge reports it),
/// and Environment `prod` admitting it through the pattern `web-api`.
async fn setup() -> Option<(crate::common::TestDb, Arc<PostgresDb>, axum::Router)> {
    let (tdb, pg) = fresh_pg().await?;
    pg.put_connection(&ForgeConnection {
        id: "gh".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "github-app".into(),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    let repo = RepoRef {
        owner: "acme".into(),
        name: "Web-API".into(),
    };
    pg.bind_repo("gh", &repo, "acme", "Web-API").await.unwrap();
    let app = app(pg.clone());
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/prod",
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/prod/eligibility",
        Some(serde_json::json!({ "all_projects": false, "projects": ["web-api"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    Some((tdb, pg, app))
}

/// A grant typed `web-api` is `Web-API`'s: stored under the Project's
/// spelling and read for its Runs. Eligibility is as before: the pattern
/// `web-api` admits `Web-API`.
/// Kills: the exact `project = $3` match on grants.
#[tokio::test]
async fn a_grant_typed_in_another_case_applies_to_the_project() {
    let Some((_tdb, pg, app)) = setup().await else {
        return;
    };
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/prod/projects/web-api/privilege-grant",
        Some(serde_json::json!({
            "privileged_images": [{ "image_digest": "sha256:abc123", "privileged": true }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");

    let governance = pg
        .deploy_governance("acme", "Web-API", "prod")
        .await
        .unwrap()
        .unwrap();
    assert!(
        governance.eligible,
        "eligibility unchanged: `web-api` admits `Web-API`"
    );
    let grant = governance
        .privilege_grant
        .expect("the grant applies to Web-API's Runs");
    assert_eq!(grant.project, "Web-API", "stored as the Project is spelled");
    assert_eq!(grant.privileged_images[0].image_digest, "sha256:abc123");

    // The Environment's project list shows one Project, as it is spelled.
    let (status, list) = send(
        &app,
        "GET",
        "/v1/orgs/acme/environments/prod/projects",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let list: serde_json::Value = serde_json::from_str(&list).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list[0]["project"], "Web-API");

    // Withdrawn by either spelling.
    let (status, msg) = send(
        &app,
        "DELETE",
        "/v1/orgs/acme/environments/prod/projects/WEB-api/privilege-grant",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{msg}");
    assert!(pg
        .deploy_governance("acme", "Web-API", "prod")
        .await
        .unwrap()
        .unwrap()
        .privilege_grant
        .is_none());
}

/// An overlay typed `web-api` tightens `Web-API`'s Runs: its approver is in
/// the effective rules the Project's Runs are held to.
/// Kills: the exact match on overlays (the fail-open case: the tightening
/// shown and not in force).
#[tokio::test]
async fn an_overlay_typed_in_another_case_applies_to_the_project() {
    let Some((_tdb, pg, app)) = setup().await else {
        return;
    };
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/prod/projects/web-api/overlay",
        Some(serde_json::json!({ "approvers": ["anonymous"], "require_reason": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");

    let governance = pg
        .deploy_governance("acme", "Web-API", "prod")
        .await
        .unwrap()
        .unwrap();
    let overlay = governance
        .overlay
        .expect("the overlay applies to Web-API's Runs");
    assert_eq!(overlay.project, "Web-API");
    let (status, body) = send(
        &app,
        "GET",
        "/v1/repos/acme/Web-API/environments/prod",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let prod: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        prod["effective"]["approvers"],
        serde_json::json!(["anonymous"])
    );
    assert_eq!(prod["effective"]["require_reason"], true);
}

/// A row stored before the fix in another spelling (here written straight
/// to the table, as an older server did) applies to the Project now, and a
/// write for the Project replaces it: one row, spelled as the Project.
/// Kills: a case-blind read left with the exact `ON CONFLICT` key (a second
/// row) or an exact update key (a spurious "changed concurrently").
#[tokio::test]
async fn a_stored_overlay_in_another_case_applies_and_is_replaced_in_place() {
    let Some((_tdb, pg, app)) = setup().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO environment_project_overlays
             (org, environment, project, approvers, updated_at, updated_by)
         VALUES ('acme', 'prod', 'web-api', '{anonymous}', 1, 'older-server')",
    )
    .execute(pg.pool_for_tests())
    .await
    .unwrap();
    let overlay = pg
        .deploy_governance("acme", "Web-API", "prod")
        .await
        .unwrap()
        .unwrap()
        .overlay
        .expect("the stored overlay applies to Web-API");
    assert_eq!(overlay.rules.approvers, vec!["anonymous".to_string()]);

    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/prod/projects/Web-API/overlay",
        Some(serde_json::json!({ "approvers": ["anonymous"], "require_reason": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT project FROM environment_project_overlays WHERE org = 'acme'")
            .fetch_all(pg.pool_for_tests())
            .await
            .unwrap();
    assert_eq!(rows, vec!["Web-API".to_string()]);

    // A second spelling cannot be added beside it, by any writer.
    let second = sqlx::query(
        "INSERT INTO environment_project_overlays
             (org, environment, project, updated_at, updated_by)
         VALUES ('acme', 'prod', 'WEB-API', 1, 'older-server')",
    )
    .execute(pg.pool_for_tests())
    .await;
    assert!(second.is_err(), "the unique key refuses a second spelling");
}

/// A grant or overlay for a name that is no Project of the org is refused
/// (409, naming it), and nothing is stored: it would be listed and never
/// read.
/// Kills: the free-text name stored as given.
#[tokio::test]
async fn a_grant_or_overlay_for_no_project_is_refused() {
    let Some((_tdb, pg, app)) = setup().await else {
        return;
    };
    // Eligible by pattern, so the refusal is the missing Project's.
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/prod/eligibility",
        Some(serde_json::json!({ "all_projects": false, "projects": ["web-*"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    for (path, body) in [
        (
            "/v1/orgs/acme/environments/prod/projects/web-apl/privilege-grant",
            serde_json::json!({ "permit_k8s_overlay": true }),
        ),
        (
            "/v1/orgs/acme/environments/prod/projects/web-apl/overlay",
            serde_json::json!({ "approvers": ["anonymous"] }),
        ),
    ] {
        let (status, msg) = send(&app, "PUT", path, Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}: {msg}");
        assert!(msg.contains("`web-apl`"), "names the project: {msg}");
    }
    let governance = pg
        .deploy_governance("acme", "web-apl", "prod")
        .await
        .unwrap()
        .unwrap();
    assert!(governance.overlay.is_none() && governance.privilege_grant.is_none());
}
