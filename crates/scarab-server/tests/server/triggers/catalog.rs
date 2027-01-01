//! Pipeline dispatch catalog + interface describe endpoints (ADR-0043 slice 3),
//! end-to-end over the HTTP router with in-memory fakes — hermetic, no Postgres.
//!
//! Covers: the catalog lists `.scarab/*.{yaml,yml}` with correct `manual`/`api`
//! flags and the resolved SHA, excludes `.scarab/lib/**`, tolerates an absent
//! `.scarab/` (empty list) and a single unparseable file (per-file error, rest
//! still list); the interface describe returns the compiled typed `ParamSpec`s
//! (an optional param with a default, a choice with options) + SHA + opt-in
//! flags; a bad name is a 404 and a compile error a structured 4xx (never 500).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_engine::Db;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, InMemoryDb, InMemoryObjectStore};

// A manual+api dispatchable pipeline declaring a typed interface: a required
// choice with options, and an optional number with a default.
const DEPLOY_YAML: &str = r#"
on:
  manual: {}
  api: {}
interface:
  inputs:
    - { name: region, type: choice, options: [us-east-1, eu-west-1], description: "target region" }
    - { name: replicas, type: number, required: false, default: 2 }
steps:
  - id: ship
    image: busybox
    command: ["deploy", "${{ inputs.region }}"]
"#;

// A push-only pipeline (not dispatchable) — appears in the catalog with both
// flags false.
const CI_YAML: &str = "on: { push: {} }\nsteps: [{ id: build, image: busybox }]";

fn app(forge: scarab_testkit::FakeForge) -> axum::Router {
    app_with(forge, |st| st)
}

fn app_with(
    forge: scarab_testkit::FakeForge,
    extra: impl FnOnce(AppState) -> AppState,
) -> axum::Router {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let forge: Arc<dyn scarab_forge::ForgePort> = Arc::new(forge);
    router(extra(
        AppState::new(db as Arc<dyn Db>, clock, logs).with_forge(forge),
    ))
}

async fn get_json(app: &axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, body)
}

/// A GET whose answer is read as text: a refusal's body is plain text.
async fn get_text(app: &axum::Router, uri: &str) -> (StatusCode, String) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn catalog_lists_pipelines_with_flags_and_resolved_sha_excluding_lib() {
    let forge = scarab_testkit::FakeForge::new()
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        .with_file(".scarab/ci.yml", CI_YAML)
        // A library under .scarab/lib/** must NOT appear in the catalog.
        .with_file(
            ".scarab/lib/build.yaml",
            "steps: [{ id: b, image: busybox }]",
        )
        // Nor a file marked `kind: library` directly under .scarab/ (ADR-0076 §2).
        .with_file(
            ".scarab/shared.yaml",
            "kind: library\nsteps: [{ id: b, image: busybox }]",
        )
        .with_commit("refs/heads/main", "sha-abc123");

    let app = app(forge);
    let (status, body) = get_json(&app, "/v1/repos/acme/web/pipelines?ref=refs/heads/main").await;
    assert_eq!(status, StatusCode::OK);

    // The ref resolved to the seeded concrete commit.
    assert_eq!(body["sha"], "sha-abc123");

    let pipelines = body["pipelines"].as_array().unwrap();
    let names: Vec<&str> = pipelines
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["ci", "deploy"],
        "path-sorted bare names, lib excluded"
    );

    let deploy = pipelines.iter().find(|p| p["name"] == "deploy").unwrap();
    assert_eq!(deploy["manual"], true);
    assert_eq!(deploy["api"], true);

    let ci = pipelines.iter().find(|p| p["name"] == "ci").unwrap();
    assert_eq!(
        ci["manual"], false,
        "push-only pipeline is not manually dispatchable"
    );
    assert_eq!(ci["api"], false);
}

/// A file with a `name:` has Runs under that name, not the one it is
/// dispatched by; the page matches the two by `run_name`. Kills: a catalog
/// that leaves the name or the category out, and one that lists a pipeline
/// as unreadable for a category it cannot use.
#[tokio::test]
async fn catalog_gives_the_category_and_the_name_runs_carry() {
    let forge = scarab_testkit::FakeForge::new()
        .with_file(
            ".scarab/deploy.yaml",
            "name: Ship it\ndisplay_category: Deploys\non: { manual: {} }\nsteps: [{ id: a, image: busybox }]",
        )
        .with_file(
            ".scarab/smoke.yaml",
            "display_category: [Deploys]\non: { manual: {} }\nsteps: [{ id: a, image: busybox }]",
        );
    let (status, body) = get_json(&app(forge), "/v1/repos/acme/web/pipelines").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["pipelines"],
        serde_json::json!([
            { "name": "deploy", "run_name": "Ship it", "display_category": "Deploys",
              "manual": true, "api": false },
            { "name": "smoke", "manual": true, "api": false },
        ])
    );
}

/// The Steps the page draws are those of the Run it would start, the gate
/// its Environment adds included. Kills: drawing the file's Steps alone,
/// which promises a deploy that starts at once; calling a gate of an
/// Environment with no approvers an approval; and a plan with no word that
/// the Environment takes no Run from this branch, or needs a reason.
#[tokio::test]
async fn interface_lists_the_steps_with_the_gate_the_environment_adds() {
    let yaml = "on: { manual: {} }\nenvironment: ENV\nsteps:\n  - { id: build, image: busybox }\n  - { id: hold, gate: manual }\n  - { id: rollout, image: busybox, needs: [build], deploy: true }\n  - { id: notify, image: busybox, needs: [hold], deploy: true }\n";
    let forge = scarab_testkit::FakeForge::new()
        .with_file(".scarab/prod.yaml", yaml.replace("ENV", "prod"))
        .with_file(".scarab/dev.yaml", yaml.replace("ENV", "dev"))
        .with_file(".scarab/live.yaml", yaml.replace("ENV", "live"))
        .with_file(".scarab/gone.yaml", yaml.replace("ENV", "gone"));
    let releases_only = scarab_project::EnvironmentProtectionRules {
        allowed_refs: vec!["refs/tags/*".into()],
        require_reason: true,
        ..Default::default()
    };
    let approvers = scarab_project::EnvironmentProtectionRules {
        approvers: vec!["ana".into(), "ben".into()],
        ..Default::default()
    };
    let governance = scarab_testkit::InMemoryEnvironmentGovernance::new()
        .with_project_overlay("acme", "web", "prod", approvers)
        .with_project_overlay("acme", "web", "dev", Default::default())
        .with_project_overlay("acme", "web", "live", releases_only);
    let app = app_with(forge, |st| {
        st.with_environment_governance(Arc::new(governance))
    });
    let steps = |body: &serde_json::Value| -> Vec<(String, serde_json::Value, bool)> {
        body["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["id"].as_str().unwrap().to_string(),
                    s["needs"].clone(),
                    s["environment_approval_gate"].as_bool().unwrap(),
                )
            })
            .collect()
    };
    let step =
        |id: &str, needs: &[&str], approval| (id.to_string(), serde_json::json!(needs), approval);

    let (status, body) = get_json(&app, "/v1/repos/acme/web/pipelines/prod/interface").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        steps(&body),
        vec![
            step("build", &[], false),
            step("hold", &[], true),
            step("environment-approval", &["build"], true),
            step("rollout", &["build", "environment-approval"], false),
            step("notify", &["hold"], false),
        ]
    );
    assert_eq!(body["steps"][2]["origin"][0]["kind"], "environment");
    assert_eq!(
        body["environment"],
        serde_json::json!({ "name": "prod", "approvals": 2, "reason_required": false })
    );

    let (status, body) = get_json(&app, "/v1/repos/acme/web/pipelines/dev/interface").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        steps(&body),
        vec![
            step("build", &[], false),
            step("hold", &[], false),
            step("rollout", &["build"], false),
            step("notify", &["hold"], false),
        ]
    );
    assert_eq!(
        body["environment"],
        serde_json::json!({ "name": "dev", "reason_required": false })
    );
    assert!(body.get("refused").is_none(), "{body}");

    for (pipeline, reason_required, why) in [
        ("live", true, "ref is not allowed"),
        ("gone", false, "gone"),
    ] {
        let uri = format!("/v1/repos/acme/web/pipelines/{pipeline}/interface");
        let (status, body) = get_json(&app, &uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["environment"]["reason_required"], reason_required);
        let refused = body["refused"].as_str().unwrap_or_default();
        assert!(refused.contains(why), "{body}");
    }
}

#[tokio::test]
async fn catalog_of_absent_scarab_dir_is_empty_not_an_error() {
    // No `.scarab/*` files seeded → list_dir_at_ref yields nothing. The
    // catalog reads `HEAD` as a dispatch does: the default branch's commit.
    let forge = scarab_testkit::FakeForge::new().with_branch("main", "sha-empty");
    let app = app(forge);
    let (status, body) = get_json(&app, "/v1/repos/acme/web/pipelines").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["sha"], "sha-empty");
    assert!(body["pipelines"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn catalog_flags_a_single_unparseable_file_without_failing_the_list() {
    let forge = scarab_testkit::FakeForge::new()
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        // Malformed YAML — `on:` cannot parse.
        .with_file(".scarab/broken.yaml", "on: [this is not a map");
    let app = app(forge);
    let (status, body) = get_json(&app, "/v1/repos/acme/web/pipelines").await;
    assert_eq!(status, StatusCode::OK);

    let pipelines = body["pipelines"].as_array().unwrap();
    assert_eq!(
        pipelines.len(),
        2,
        "both files listed; the broken one is flagged"
    );
    let broken = pipelines.iter().find(|p| p["name"] == "broken").unwrap();
    assert!(
        broken["error"].as_str().is_some(),
        "broken file carries an error"
    );
    let deploy = pipelines.iter().find(|p| p["name"] == "deploy").unwrap();
    assert!(
        deploy["error"].is_null(),
        "the good sibling still lists cleanly"
    );
}

#[tokio::test]
async fn interface_returns_typed_specs_and_resolved_sha() {
    let forge = scarab_testkit::FakeForge::new()
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        .with_commit("refs/heads/main", "sha-deadbeef");
    let app = app(forge);

    let (status, body) = get_json(
        &app,
        "/v1/repos/acme/web/pipelines/deploy/interface?ref=refs/heads/main",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["sha"], "sha-deadbeef");
    assert_eq!(body["manual"], true);
    assert_eq!(body["api"], true);

    let inputs = body["inputs"].as_array().unwrap();
    assert_eq!(inputs.len(), 2);

    let region = inputs.iter().find(|p| p["name"] == "region").unwrap();
    assert_eq!(region["type"], "choice");
    assert_eq!(region["required"], true);
    assert_eq!(
        region["options"],
        serde_json::json!(["us-east-1", "eu-west-1"])
    );
    assert_eq!(region["description"], "target region");

    let replicas = inputs.iter().find(|p| p["name"] == "replicas").unwrap();
    assert_eq!(replicas["type"], "number");
    assert_eq!(replicas["required"], false);
    assert_eq!(
        replicas["default"],
        serde_json::json!(2),
        "optional param carries its default"
    );
}

/// A file input's `path` and `max_size` reach the form and the CLI through
/// the interface endpoint, which serves the compiled specs as they are.
#[tokio::test]
async fn interface_serves_a_file_input_s_path_and_max_size() {
    let yaml = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: notes, type: file, path: notes/release.md, max_size: 5MiB }\nsteps: [{ id: b, image: busybox }]\n";
    let forge = scarab_testkit::FakeForge::new().with_file(".scarab/notes.yaml", yaml);
    let app = app(forge);
    let (status, body) = get_json(&app, "/v1/repos/acme/web/pipelines/notes/interface").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let notes = &body["inputs"][0];
    assert_eq!(notes["type"], "file");
    assert_eq!(notes["required"], true);
    assert_eq!(notes["path"], "notes/release.md");
    assert_eq!(notes["max_size"], serde_json::json!(5 * 1024 * 1024));
}

#[tokio::test]
async fn interface_of_unknown_pipeline_is_404() {
    let forge = scarab_testkit::FakeForge::new().with_file(".scarab/deploy.yaml", DEPLOY_YAML);
    let app = app(forge);
    let (status, _) = get_json(&app, "/v1/repos/acme/web/pipelines/nope/interface").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn interface_of_a_pipeline_that_fails_to_compile_is_a_structured_4xx() {
    // A duplicate step id fails validation at compile — a 4xx diagnostic, not 500.
    let bad = "on: { manual: {} }\nsteps:\n  - { id: a, image: busybox }\n  - { id: a, image: busybox }\n";
    let forge = scarab_testkit::FakeForge::new().with_file(".scarab/bad.yaml", bad);
    let app = app(forge);
    let (status, _) = get_json(&app, "/v1/repos/acme/web/pipelines/bad/interface").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "compile error is a fail-closed 4xx"
    );
}

/// `deploy.yaml` and `deploy.yml` side by side are two pipelines (flow audit
/// 0.14.0 L8, old C6): the catalog names each by its path, so each can be
/// picked, and a bare `deploy` is refused naming both. Before, both listed
/// as `deploy` and every read of it found the `.yaml`.
#[tokio::test]
async fn a_yaml_and_a_yml_of_one_name_are_told_apart() {
    let yml = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: only_yml, type: string }\nsteps: [{ id: b, image: busybox }]\n";
    let forge = scarab_testkit::FakeForge::new()
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        .with_file(".scarab/deploy.yml", yml)
        .with_file(".scarab/ci.yml", CI_YAML);
    let app = app(forge);

    let (status, body) = get_json(&app, "/v1/repos/acme/web/pipelines").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let names: Vec<&str> = body["pipelines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["ci", ".scarab/deploy.yaml", ".scarab/deploy.yml"]
    );

    let (status, body) = get_json(
        &app,
        "/v1/repos/acme/web/pipelines/.scarab%2Fdeploy.yml/interface",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["inputs"][0]["name"], "only_yml");

    let (status, text) = get_text(&app, "/v1/repos/acme/web/pipelines/deploy/interface").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(
        text.contains(".scarab/deploy.yaml") && text.contains(".scarab/deploy.yml"),
        "{text}"
    );
}

/// A forge error reading a pipeline file is the forge's error, never "no
/// pipeline" or a pipeline left out of the catalog (flow audit 0.14.0 L8,
/// old C7). Only the forge's "not found" means the file is absent. The
/// forge's own text goes to the server's log.
#[tokio::test]
async fn a_forge_error_reading_a_pipeline_is_not_a_missing_pipeline() {
    let forge = scarab_testkit::FakeForge::new()
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        .with_file(".scarab/ci.yml", CI_YAML);
    forge.set_read_error_for(".scarab/deploy.yaml", Some("502 Bad Gateway"));
    let app = app(forge);

    let (status, text) = get_text(&app, "/v1/repos/acme/web/pipelines/deploy/interface").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("could not read the repository"), "{text}");
    assert!(!text.contains("502 Bad Gateway"), "{text}");

    let (status, body) = get_json(&app, "/v1/repos/acme/web/pipelines").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let deploy = body["pipelines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "deploy")
        .unwrap_or_else(|| panic!("the catalog lists deploy: {body}"));
    let error = deploy["error"].as_str().unwrap_or("");
    assert!(error.starts_with("could not read the file"), "{deploy}");
    assert!(!error.contains("502 Bad Gateway"), "{deploy}");
}
