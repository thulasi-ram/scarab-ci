//! Environments + protection rules acceptance (ADR-0024, 0037) against *real*
//! Postgres via the HTTP surface. Two things are covered:
//!
//!  1. Environment **management**: since ADR-0071 the per-repo writes are
//!     410 and management is the org Environment, its baseline and
//!     eligibility, and the Project's overlay and privilege grant; the
//!     repo-scoped reads (one / list) stay.
//!  2. The new **admission model**: a deploy run suspends at a manual gate, and
//!     approving it releases the run only once the
//!     accumulated approvers satisfy the environment's rules (ADR-0037) — not by
//!     a caller-supplied approvals list (the old `POST …/deploy` is retired).
//!
//! Test-mode auth is disabled, so every approver is the `anonymous` principal;
//! we drive `admits` with that subject. Multi-distinct-approver accumulation is
//! covered at the engine level (`scarab-db-postgres/tests/db/gates/gate.rs`).
//! Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use crate::common::governance::seed_project_overlay;
use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{
    Db, DeployContext, RunId, RunStatus, Scheduler, StepId, StepSpec, StepStatus, Timestamp,
};
use scarab_project::{EnvironmentGovernanceStore, EnvironmentProtectionRules, OrgEnvironmentStore};
use scarab_secrets::{SecretProvider, SecretScope};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, FakeExecutor, FakeSecrets, InMemoryObjectStore};

fn rules(approvers: &[&str], allowed_refs: &[&str]) -> EnvironmentProtectionRules {
    EnvironmentProtectionRules {
        approvers: approvers.iter().map(|s| s.to_string()).collect(),
        allowed_refs: allowed_refs.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

fn app_state(pg: Arc<PostgresDb>) -> AppState {
    let db: Arc<dyn Db> = pg.clone();
    let clock = Arc::new(FakeClock::new(1_000));
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    AppState::new(db, clock, logs)
        .with_org_environments(pg.clone())
        .with_environment_governance(pg)
}

fn app(pg: Arc<PostgresDb>) -> axum::Router {
    router(app_state(pg))
}

fn json_req(method: &str, uri: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}
fn get_req(uri: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap()
}

/// One request through the router: the status and the body as text.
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

fn json_of(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("not JSON ({e}): {body}"))
}

/// The retired per-repo write (ADR-0071 §10, owner default 3) answers 410
/// and names where each thing it used to write went.
async fn assert_per_repo_write_gone(app: &axum::Router, method: &str, name: &str) {
    let (status, msg) = send(
        app,
        method,
        &format!("/v1/repos/acme/web/environments/{name}"),
        (method == "PUT").then(|| {
            serde_json::json!({
                "approvers": [], "wait_timer": 0, "allowed_refs": [], "concurrency": 1,
            })
        }),
    )
    .await;
    assert_eq!(status, StatusCode::GONE, "{method} {name}: {msg}");
    for pointer in [
        format!("/v1/orgs/acme/environments/{name}"),
        format!("/v1/orgs/acme/environments/{name}/eligibility"),
        format!("/v1/orgs/acme/environments/{name}/projects/web/overlay"),
        format!("/v1/orgs/acme/environments/{name}/projects/web/privilege-grant"),
    ] {
        assert!(
            msg.contains(&pointer),
            "410 body must point at {pointer}: {msg}"
        );
    }
}

/// Create the org Environment `name` (permissive baseline) and make `web`
/// eligible for it, through the API.
async fn create_environment_for_web(app: &axum::Router, name: &str) {
    let (status, msg) = send(
        app,
        "PUT",
        &format!("/v1/orgs/acme/environments/{name}"),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    let (status, msg) = send(
        app,
        "PUT",
        &format!("/v1/orgs/acme/environments/{name}/eligibility"),
        Some(serde_json::json!({ "all_projects": false, "projects": ["web"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
}

/// Eligibility patterns are stored trimmed, a pattern of only `*` is a 400
/// that points at `all_projects`, two patterns that differ only in case are
/// one listed twice, and a stored pattern matches Project names ignoring
/// case (git-bug a144fb1).
#[tokio::test]
async fn eligibility_patterns_are_trimmed_star_free_and_case_blind() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let app = app(pg.clone());
    create_environment_for_web(&app, "prod").await;
    let uri = "/v1/orgs/acme/environments/prod/eligibility";

    let (status, msg) = send(
        &app,
        "PUT",
        uri,
        Some(serde_json::json!({ "all_projects": false, "projects": ["*"] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{msg}");
    assert!(
        msg.contains("admits every project") && msg.contains("`all_projects`"),
        "{msg}"
    );
    let (status, msg) = send(
        &app,
        "PUT",
        uri,
        Some(serde_json::json!({ "all_projects": false, "projects": ["web", "WEB "] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{msg}");
    assert!(msg.contains("listed twice"), "{msg}");

    let (status, msg) = send(
        &app,
        "PUT",
        uri,
        Some(serde_json::json!({ "all_projects": false, "projects": ["  Web* ", "api"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    assert_eq!(
        json_of(&msg)["projects"],
        serde_json::json!(["api", "Web*"]),
        "stored trimmed, case kept (the store answers them sorted)"
    );
    let (_, body) = send(&app, "GET", "/v1/repos/acme/web-api/environments", None).await;
    let listed = json_of(&body);
    assert_eq!(listed[0]["name"], "prod", "{body}");
    assert_eq!(
        listed[0]["eligible"], true,
        "`Web*` admits `web-api`: {body}"
    );

    tdb.cleanup().await;
}

/// Was: put / get / list / delete over `/v1/repos/{org}/{repo}/environments`.
/// Since ADR-0071 the writes are 410 and the same management happens on the
/// org Environment and the Project's overlay and grant; the repo-scoped GETs
/// (one, list) are what they always were — reads — now of
/// what governs the Project.
#[tokio::test]
async fn environment_management_crud_over_repo_scoped_routes() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let app = app(pg.clone());

    // The retired writes: 410 with the pointer, and nothing created.
    assert_per_repo_write_gone(&app, "PUT", "prod").await;
    assert_per_repo_write_gone(&app, "DELETE", "prod").await;
    assert!(pg
        .get_org_environment("acme", "prod")
        .await
        .unwrap()
        .is_none());

    // The replacement for "PUT prod + staging under repo acme/web": org
    // Environments `web` is eligible for, and `web`'s own rules for prod as
    // its overlay.
    create_environment_for_web(&app, "prod").await;
    create_environment_for_web(&app, "staging").await;
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/prod/projects/web/overlay",
        Some(serde_json::json!({
            "approvers": ["anonymous"], "allowed_refs": ["refs/heads/main"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");

    // A Project the Environment does not admit has nothing to tighten.
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/prod/projects/api/overlay",
        Some(serde_json::json!({ "approvers": ["anonymous"] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{msg}");
    assert!(msg.contains("eligible"), "{msg}");

    // GET one: baseline, overlay and the effective rules admission enforces.
    let (status, body) = send(&app, "GET", "/v1/repos/acme/web/environments/prod", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let prod = json_of(&body);
    assert_eq!(
        prod["overlay"]["approvers"],
        serde_json::json!(["anonymous"])
    );
    assert_eq!(
        prod["effective"]["approvers"],
        serde_json::json!(["anonymous"])
    );
    assert_eq!(
        prod["effective"]["allowed_ref_layers"],
        serde_json::json!([[], ["refs/heads/main"]])
    );

    // LIST returns both, alphabetical.
    let (status, body) = send(&app, "GET", "/v1/repos/acme/web/environments", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let names = |body: &str| -> Vec<String> {
        json_of(body)
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(names(&body), vec!["prod", "staging"]);

    // The privileges the per-repo rules carried are an org admin's grant
    // now; an entry that can never match an image is refused.
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/staging/projects/web/privilege-grant",
        Some(serde_json::json!({
            "privileged_images": [{ "image_digest": "latest", "privileged": true }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{msg}");
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/staging/projects/web/privilege-grant",
        Some(serde_json::json!({
            "privileged_images": [{ "image_digest": "sha256:abc123", "privileged": true }],
            "permit_k8s_overlay": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    let (_, body) = send(&app, "GET", "/v1/repos/acme/web/environments/staging", None).await;
    let staging = json_of(&body);
    assert_eq!(staging["privilege_grant"]["permit_k8s_overlay"], true);
    assert_eq!(
        staging["privilege_grant"]["privileged_images"][0]["image_digest"],
        "sha256:abc123"
    );

    // Deleting staging: refused while `web` holds a grant there (an
    // Environment deletion never drops a Project's privileges silently)…
    let (status, msg) = send(&app, "DELETE", "/v1/orgs/acme/environments/staging", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{msg}");
    // …then, with the grant withdrawn, it goes, and it's gone from the list.
    let (status, msg) = send(
        &app,
        "DELETE",
        "/v1/orgs/acme/environments/staging/projects/web/privilege-grant",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{msg}");
    let (status, msg) = send(&app, "DELETE", "/v1/orgs/acme/environments/staging", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{msg}");
    assert!(pg
        .get_org_environment("acme", "staging")
        .await
        .unwrap()
        .is_none());
    let (_, body) = send(&app, "GET", "/v1/repos/acme/web/environments", None).await;
    assert_eq!(names(&body), vec!["prod"]);

    // Removing `web`'s overlay leaves prod governed by its baseline alone.
    let overlay = "/v1/orgs/acme/environments/prod/projects/web/overlay";
    let (status, _) = send(&app, "DELETE", overlay, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send(&app, "DELETE", overlay, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "already gone");
    let (_, body) = send(&app, "GET", "/v1/repos/acme/web/environments/prod", None).await;
    assert_eq!(json_of(&body)["overlay"], serde_json::Value::Null);

    tdb.cleanup().await;
}

/// Was: the per-repo PUT accepted the UI form's body without `secret_scope`
/// / `oidc_subject` and stamped both from the `(org, repo, name)` path, so
/// callers could not inject a bogus scope. Under ADR-0071 neither is stored
/// at all: the overlay body has no such fields (sending one is refused, not
/// ignored), and the EnvironmentProjectSecretScope a Deploy Run resolves is
/// derived from the coordinates by the server — pinned here through the
/// secret matrix, which reads `web`'s `prod` column at exactly
/// `EnvironmentProject { acme, web, prod }`.
#[tokio::test]
async fn put_environment_stamps_canonical_scope_and_subject_when_body_omits_them() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let fake = Arc::new(FakeSecrets::new());
    let secrets: Arc<dyn SecretProvider> = fake.clone();
    let app = router(app_state(pg.clone()).with_secrets(secrets));

    // The old route, with exactly the body the old env form sent.
    assert_per_repo_write_gone(&app, "PUT", "prod").await;

    create_environment_for_web(&app, "prod").await;
    // A secret in the Environment once it exists (a create over secrets left
    // from an earlier Environment of the name is refused).
    fake.put(
        &SecretScope::EnvironmentProject {
            org: "acme".into(),
            project: "web".into(),
            environment: "prod".into(),
        },
        scarab_secrets::Secret {
            key: "DEPLOY_KEY".into(),
            value: b"k".to_vec(),
        },
    )
    .await
    .unwrap();
    // Exactly the body the new "Tighten for this project" form sends — no
    // scope, no subject.
    let overlay = "/v1/orgs/acme/environments/prod/projects/web/overlay";
    let (status, msg) = send(
        &app,
        "PUT",
        overlay,
        Some(serde_json::json!({
            "approvers": ["anonymous"],
            "wait_timer_s": 0,
            "allowed_refs": ["refs/heads/main"],
            "require_reason": false,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");

    // A caller cannot supply a scope or a subject: the fields do not exist,
    // and an unknown field is a 4xx, never silently dropped.
    for injected in [
        serde_json::json!({ "secret_scope": { "Org": { "org": "evil" } } }),
        serde_json::json!({ "oidc_subject": "scarab:org/evil/repo/x/env/prod" }),
    ] {
        let (status, msg) = send(&app, "PUT", overlay, Some(injected)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{msg}");
    }

    // The server derived the canonical scope from the coordinates.
    let (status, body) = send(&app, "GET", "/v1/repos/acme/web/secrets/matrix", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let m = json_of(&body);
    let rows = m["keys"].as_array().unwrap();
    let key = rows.iter().find(|r| r["key"] == "DEPLOY_KEY").unwrap();
    assert_eq!(key["status"]["prod"], "set", "{m}");

    tdb.cleanup().await;
}

/// ADR-0057 §3: `require_reason` persists and round-trips, and defaults
/// **off** (fail-open) when a body omits it. Was: through the per-repo PUT.
/// Now the same holds on both layers that carry it — a Project's overlay
/// and the Environment's baseline — and the effective rules (what admission
/// enforces) hold it when either layer sets it.
#[tokio::test]
async fn require_reason_persists_and_defaults_off_through_the_api() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let app = app(pg.clone());

    assert_per_repo_write_gone(&app, "PUT", "prod").await;
    create_environment_for_web(&app, "legacy").await;
    create_environment_for_web(&app, "prod").await;

    // An overlay body that OMITS require_reason → stored off.
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/legacy/projects/web/overlay",
        Some(serde_json::json!({ "approvers": [], "allowed_refs": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    let stored = pg
        .deploy_governance("acme", "web", "legacy")
        .await
        .unwrap()
        .expect("environment stored");
    assert!(
        !stored.overlay.expect("overlay stored").rules.require_reason,
        "an omitted require_reason defaults off (fail-open)"
    );

    // An overlay that SETS it → persists, reads back, and is effective.
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/prod/projects/web/overlay",
        Some(serde_json::json!({ "require_reason": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    let (status, body) = send(&app, "GET", "/v1/repos/acme/web/environments/prod", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let env = json_of(&body);
    assert_eq!(env["overlay"]["require_reason"], true, "round-trips: {env}");
    assert_eq!(env["effective"]["require_reason"], true, "{env}");
    assert_eq!(env["baseline"]["require_reason"], false, "{env}");

    // The baseline: omitted → off; set → persists and is effective for a
    // Project with no overlay of its own.
    let protection = "/v1/orgs/acme/environments/legacy/protection";
    let (status, msg) = send(&app, "PUT", protection, Some(serde_json::json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    let (_, body) = send(&app, "GET", protection, None).await;
    assert_eq!(json_of(&body)["require_reason"], false, "{body}");
    let (status, msg) = send(
        &app,
        "PUT",
        protection,
        Some(serde_json::json!({ "require_reason": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    let (_, body) = send(&app, "GET", protection, None).await;
    assert_eq!(json_of(&body)["require_reason"], true, "{body}");
    let (_, body) = send(&app, "GET", "/v1/repos/acme/web/environments/legacy", None).await;
    assert_eq!(
        json_of(&body)["effective"]["require_reason"],
        true,
        "{body}"
    );

    tdb.cleanup().await;
}

/// Drive a deploy run to its manual gate, then approve it via HTTP. The gate
/// releases only when the environment's rules admit the accumulated
/// approver; otherwise the run stays suspended.
async fn drive_to_gate(pg: &Arc<PostgresDb>, run: &RunId) {
    let (a, g, b) = (
        StepId("a".into()),
        StepId("gate".into()),
        StepId("b".into()),
    );
    let spec = StepSpec {
        image: "busybox".into(),
        command: vec!["true".into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: None,
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: None,
        registry_auth: None,
        build: None,
        artifacts: vec![],
        placement_profiles: vec![],
        resources: Default::default(),
        k8s_overlay: None,
        service_take: None,
        registry_auth_decided_off: false,
        run_file_roots: Vec::new(),
        org: None,
        project: None,
        identities: Vec::new(),
        identity_targets: Default::default(),
        admitted_identities: Vec::new(),
        library: Default::default(),
        credential_server_token: None,
        resolved_secrets: Default::default(),
        services: Vec::new(),
        uses: Vec::new(),
        matrix_values: Default::default(),
        scope: None,
        check_lane: None,
        allow_failure: None,
    };
    pg.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
    pg.create_step_run(run, &a, Some(&spec), &[], Timestamp(0))
        .await
        .unwrap();
    pg.create_step_run(run, &g, None, std::slice::from_ref(&a), Timestamp(0))
        .await
        .unwrap();
    pg.set_step_gate(run, &g, "manual", None).await.unwrap();
    pg.create_step_run(run, &b, Some(&spec), std::slice::from_ref(&g), Timestamp(0))
        .await
        .unwrap();

    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded); // A
    let sched = Scheduler::new(pg.as_ref(), &clock, &exec, "sched");
    sched.tick(run).await.unwrap(); // run A
    sched.tick(run).await.unwrap(); // reach gate, suspend
    assert_eq!(
        pg.run_status(run).await.unwrap(),
        Some(RunStatus::Suspended)
    );
}

#[tokio::test]
async fn deploy_gate_releases_only_when_admitted() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let app = app(pg.clone());

    let ctx = DeployContext {
        org: "acme".into(),
        project: "web".into(),
        environment: "prod".into(),
        git_ref: "refs/heads/main".into(),
        locked_out: false,
        environment_id: None,
    };
    let approve = |id: &str, body: serde_json::Value| {
        json_req("POST", &format!("/v1/runs/{id}/gates/gate/approve"), body)
    };

    // --- Case 1: approver requirement NOT met by the anonymous approver ---
    // (ADR-0071: `web`'s overlay over the permissive baseline.)
    seed_project_overlay(
        &pg,
        "acme",
        "web",
        "prod",
        rules(&["alice"], &["refs/heads/main"]), // requires alice, not anonymous
    )
    .await;
    let run1 = RunId("deploy-blocked".into());
    drive_to_gate(&pg, &run1).await;
    pg.set_run_deploy_context(&run1, &ctx).await.unwrap();

    let resp = app
        .clone()
        .oneshot(approve(
            "deploy-blocked",
            crate::common::approve_body(pg.as_ref(), &run1, "gate").await,
        ))
        .await
        .unwrap();
    // Not an approver: refused, nothing recorded (flow audit B4).
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        pg.run_status(&run1).await.unwrap(),
        Some(RunStatus::Suspended),
        "unmet approver → gate stays closed"
    );

    // --- Case 2: approver requirement satisfied by the anonymous approver ---
    seed_project_overlay(
        &pg,
        "acme",
        "web",
        "prod",
        rules(&["anonymous"], &["refs/heads/main"]),
    )
    .await;
    let run2 = RunId("deploy-ok".into());
    drive_to_gate(&pg, &run2).await;
    pg.set_run_deploy_context(&run2, &ctx).await.unwrap();

    let body = crate::common::approve_body(pg.as_ref(), &run2, "gate").await;
    let resp = app
        .clone()
        .oneshot(approve("deploy-ok", body))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert_eq!(
        pg.run_status(&run2).await.unwrap(),
        Some(RunStatus::Running),
        "admitted → gate released, run resumes"
    );
    assert_eq!(
        pg.steps_of_run(&run2)
            .await
            .unwrap()
            .iter()
            .find(|s| s.step.0 == "gate")
            .unwrap()
            .status,
        StepStatus::Succeeded
    );

    tdb.cleanup().await;
}

/// The advisory secret parity matrix reports effective status per environment
/// (ADR-0037): a key defined at the repo scope is `inherited` by every env; a
/// key defined only at one env's scope is `set` there and `unset` elsewhere.
#[tokio::test]
async fn secret_matrix_reports_effective_status() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    for name in ["prod", "staging"] {
        seed_project_overlay(&pg, "acme", "web", name, rules(&[], &[])).await;
    }
    // SHARED lives once at repo scope; PROD_ONLY only at prod's env scope.
    let secrets = FakeSecrets::new()
        .with_secret(
            &SecretScope::Repo {
                org: "acme".into(),
                repo: "web".into(),
            },
            "SHARED",
            b"x",
        )
        .with_secret(
            &SecretScope::EnvironmentProject {
                org: "acme".into(),
                project: "web".into(),
                environment: "prod".into(),
            },
            "PROD_ONLY",
            b"y",
        );
    let db: Arc<dyn Db> = pg.clone();
    let clock = Arc::new(FakeClock::new(1_000));
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let secrets: Arc<dyn SecretProvider> = Arc::new(secrets);
    let app = router(
        AppState::new(db, clock, logs)
            .with_environment_governance(pg.clone())
            .with_secrets(secrets),
    );

    let resp = app
        .oneshot(get_req("/v1/repos/acme/web/secrets/matrix"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let m: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(m["environments"], serde_json::json!(["prod", "staging"]));
    // The repo-scope default is the leftmost column (ADR-0060) — the thing the
    // environments fall through to, addressed by the reserved empty id.
    assert_eq!(m["columns"], serde_json::json!(["", "prod", "staging"]));
    let rows = m["keys"].as_array().unwrap();
    let find = |k: &str| rows.iter().find(|r| r["key"] == k).unwrap();
    // Defined once at repo scope: set THERE, inherited everywhere else — and the
    // cells name what they'd be overriding.
    assert_eq!(
        find("SHARED")["status"],
        serde_json::json!({ "": "set", "prod": "inherited", "staging": "inherited" })
    );
    assert_eq!(
        find("SHARED")["inherited_from"],
        serde_json::json!({ "prod": "repo", "staging": "repo" })
    );
    // Defined at one environment only: the repo default is genuinely empty.
    assert_eq!(
        find("PROD_ONLY")["status"],
        serde_json::json!({ "": "unset", "prod": "set", "staging": "unset" })
    );
    assert_eq!(find("PROD_ONLY")["inherited_from"], serde_json::json!({}));

    tdb.cleanup().await;
}

/// Flow audit B5 (git-bug 3558d96): a rerun into an Environment with no
/// approvers checks its allowed refs again, as one with approvers does. A
/// Run from `feature/x` deploys to `staging` (no approvers, any ref); an
/// admin then restricts `staging` to `main`; the rerun of the deploy Step
/// is refused, with the reason the approvers case gives, and resolves no
/// secret.
#[tokio::test]
async fn a_rerun_rechecks_allowed_refs_without_approvers() {
    use scarab_engine::FailureKind;
    use scarab_forge::{Event, RepoRef};
    use scarab_server::{trigger_run_from_event, AdmissionPorts, SecretInjectingExecutor};
    use scarab_testkit::FakeForge;

    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let app = app(pg.clone());
    create_environment_for_web(&app, "staging").await;

    const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
    const YAML: &str = r#"
on:
  push: {}
environment: staging
steps:
  - { id: ship, image: busybox, command: ["true"], secrets: [DEPLOY_TOKEN] }
"#;
    let forge = FakeForge::new()
        .with_file(".scarab/ci.yaml", YAML)
        .with_commit("refs/heads/feature/x", SHA);
    let clock = FakeClock::new(1_000);
    let event = Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        r#ref: "refs/heads/feature/x".into(),
        after: SHA.into(),
        message: "ship it".into(),
        before: String::new(),
        changed_paths: Default::default(),
    };
    let runs = trigger_run_from_event(
        &forge,
        pg.as_ref(),
        &clock,
        AdmissionPorts::governance(Some(pg.as_ref())),
        &event,
    )
    .await
    .expect("admitted: `staging` allows any ref");
    let run = runs[0].clone();

    let secrets = Arc::new(FakeSecrets::new().with_secret(
        &SecretScope::EnvironmentProject {
            org: "acme".into(),
            project: "web".into(),
            environment: "staging".into(),
        },
        "DEPLOY_TOKEN",
        b"s3cret",
    ));
    let backend = Arc::new(FakeExecutor::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let exec = SecretInjectingExecutor::new(backend.clone(), pg.clone(), secrets, logs)
        .with_environment_governance(pg.clone());
    let sched = Scheduler::new(pg.as_ref(), &clock, &exec, "sched");
    let ship = StepId("ship".into());
    let tick = || async {
        backend.script_outcome(ExecState::Succeeded);
        sched.tick(&run).await.unwrap();
    };
    tick().await;
    tick().await;
    let step = |pg: Arc<PostgresDb>| {
        let run = run.clone();
        async move {
            pg.steps_of_run(&run)
                .await
                .unwrap()
                .into_iter()
                .find(|s| s.step.0 == "ship")
                .unwrap()
        }
    };
    assert_eq!(step(pg.clone()).await.status, StepStatus::Succeeded);

    // An admin restricts `staging` to `main`.
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/staging/protection",
        Some(serde_json::json!({ "allowed_refs": ["refs/heads/main"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");

    let (status, msg) = send(
        &app,
        "POST",
        &format!("/v1/runs/{}/steps/ship/rerun", run.0),
        None,
    )
    .await;
    assert!(status.is_success(), "{status}: {msg}");
    tick().await;
    tick().await;

    let rerun = step(pg.clone()).await;
    assert_eq!(rerun.status, StepStatus::Failed, "{rerun:?}");
    let attempts = pg.attempts_of_step(&run, &ship).await.unwrap();
    let last = attempts.last().unwrap();
    assert_eq!(last.failure, Some(FailureKind::Config), "{attempts:?}");
    let why = last.failure_detail.clone().unwrap_or_default();
    assert!(
        why.contains(
            "ref `refs/heads/feature/x` is no longer allowed to deploy to environment `staging`"
        ),
        "{why}"
    );
    assert_eq!(
        backend.launch_count(&FakeExecutor::handle_for(&rerun)),
        0,
        "the rerun is not started, so no secret reaches it"
    );

    tdb.cleanup().await;
}
