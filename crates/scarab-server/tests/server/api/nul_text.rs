//! Postgres cannot store U+0000 in `text` or `jsonb`, so a NUL reaching a
//! write failed it with a 500 (git-bug 10584e2). Each path that takes text
//! from outside: a caller's request with one is refused with a 400; a forge's
//! commit subject or pull request title, and a Step's results, are stored
//! with the NUL removed or replaced. PG-backed: the in-memory store accepts a
//! NUL, so only Postgres shows the failure.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;

use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{Attempt, AttemptId, AttemptOutcome, RunId, StepId, StepStatus, Timestamp};
use scarab_forge::{Event, RepoRef};
use scarab_server::{
    results_token_message, router, trigger_runs_from_event, AdmissionPorts, AppState, LogService,
};
use scarab_testkit::{FakeClock, FakeForge, InMemoryDb, InMemoryObjectStore};

use crate::step_up_harness::harness;

const SHA: &str = "1234567890abcdef1234567890abcdef12345678";

async fn pg() -> Option<(crate::common::TestDb, Arc<PostgresDb>)> {
    let tdb = crate::common::migrated_db().await?;
    let db = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    db.migrate().await.unwrap();
    Some((tdb, db))
}

fn state(db: Arc<PostgresDb>) -> AppState {
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    AppState::new(db, Arc::new(FakeClock::new(1_000)), logs)
}

async fn post(app: &axum::Router, uri: &str, body: serde_json::Value) -> (StatusCode, String) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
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

/// A dispatch reason, from the dispatch endpoint or an inline `POST /v1/runs`,
/// holding a NUL is a 400, and no Run is created.
#[tokio::test]
async fn a_nul_in_a_dispatch_reason_is_a_400() {
    let Some((tdb, db)) = pg().await else {
        return;
    };
    let forge = Arc::new(
        FakeForge::new()
            .with_file(
                ".scarab/ship.yaml",
                "on:\n  manual: {}\nsteps:\n  - { id: ship, image: busybox, command: [\"true\"] }\n",
            )
            .with_commit("refs/heads/main", SHA),
    );
    let app = router(state(db.clone()).with_forge(forge));

    let (status, body) = post(
        &app,
        "/v1/repos/acme/web/dispatch",
        json!({ "ref": "refs/heads/main", "pipeline": "ship", "reason": "ship\u{0} it" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("NUL"), "{body}");

    let (status, body) = post(
        &app,
        "/v1/runs",
        json!({
            "pipeline": {
                "ir_version": 1,
                "steps": [{ "id": "build", "image": "busybox:latest", "command": ["true"] }]
            },
            "reason": "ship\u{0} it"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    assert!(db.list_runs(10).await.unwrap().is_empty());
    tdb.cleanup().await;
}

/// A NUL in a path, in a query and in a body, for a `text` column and for a
/// `jsonb` one, is a 400 that says so. The letters `\u0000` in a text are no
/// NUL.
/// Kills: a route, or a part of a request, in which a NUL reaches Postgres.
#[tokio::test]
async fn a_nul_anywhere_in_a_request_is_a_400() {
    let Some((tdb, db)) = pg().await else {
        return;
    };
    let app = router(state(db.clone()).with_member_groups(db.clone()));
    let send = |method: &'static str, uri: &'static str, body: &'static str| {
        let sent_as = match uri {
            "/oauth/token" => "application/x-www-form-urlencoded",
            _ => "application/json",
        };
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", sent_as)
            .body(Body::from(body))
            .unwrap();
        let app = app.clone();
        async move {
            let answer = app.oneshot(request).await.unwrap();
            let status = answer.status();
            let text = axum::body::to_bytes(answer.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&text).into_owned())
        }
    };
    let run = |argument: &str| {
        format!(
            r#"{{"pipeline":{{"ir_version":1,"steps":[{{"id":"a","image":"b","command":["{argument}"]}}]}}}}"#
        )
        .leak() as &'static str
    };
    for (method, uri, body) in [
        (
            "GET",
            "/v1/repos/acme/web/pipelines/recent-runs?after=a%00",
            "",
        ),
        ("GET", "/v1/repos/acme/we%00b/pipelines/recent-runs", ""),
        ("POST", "/v1/orgs/acme/groups", r#"{"name":"a\u0000b"}"#),
        // The pipeline is stored as `jsonb`.
        ("POST", "/v1/runs", run(r"a\u0000")),
        ("DELETE", "/v1/secrets?org=acme&name=a%00", ""),
        // A form, with the error RFC 6749 gives.
        ("POST", "/oauth/token", "grant_type=a%00"),
        ("POST", "/oauth/token", "grant_type=a\0"),
    ] {
        let (status, text) = send(method, uri, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}: {text}");
        assert!(text.contains("NUL"), "{method} {uri}: {text}");
    }
    let (_, text) = send("POST", "/oauth/token", "grant_type=a%00").await;
    assert!(text.contains(r#""error":"invalid_request""#), "{text}");
    // A body that arrives in two pieces, cut inside the escape.
    let pieces = [r#"{"name":"a\u00"#, r#"00b"}"#].map(Ok::<_, std::io::Error>);
    let request = Request::post("/v1/orgs/acme/groups")
        .header("content-type", "application/json")
        .body(Body::from_stream(futures::stream::iter(pieces)))
        .unwrap();
    let answer = app.clone().oneshot(request).await.unwrap();
    assert_eq!(answer.status(), StatusCode::BAD_REQUEST);
    // A body that is not stored as text is the handler's. (A file:
    // `a_member_uploads_and_the_row_records_how_they_signed_in`. Results: below.)
    for uri in [
        "/webhooks/github",
        "/webhooks/forgejo",
        "/webhooks/forgejo/c1",
        "/v1/orgs/acme/plugin-installations/a/endpoints/b",
        "/v1/plugins/acme/a",
        "/v1/orgs/acme/secrets/match",
    ] {
        let (_, text) = send("POST", uri, r#"{"text":"a\u0000"}"#).await;
        assert!(!text.contains("NUL"), "{uri}: {text}");
    }
    let (status, text) = send("POST", "/v1/runs", run(r"a\\u0000")).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    tdb.cleanup().await;
}

/// A route that reads no body answers whatever is sent with it: one that is
/// over every limit, holds a NUL and never ends. Among them are the calls that
/// take access away, and those must not wait for the caller or be refused.
/// The few that refuse a body have to read it, and the document says so.
///
/// With login and step-up too, except for what asks for a passkey: the guard
/// reads the body of such a call, which the person confirms.
/// Kills: a layer in front of every route that reads the body.
#[tokio::test]
async fn a_route_that_reads_no_body_answers_whatever_is_sent() {
    use futures::StreamExt;
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        Arc::new(InMemoryDb::new()),
    ));
    let open = router(AppState::new(
        Arc::new(InMemoryDb::new()),
        Arc::new(FakeClock::new(1_000)),
        logs,
    ));
    let with_step_up = harness().app;
    let doc: serde_json::Value = serde_json::from_str(&scarab_server::openapi_json()).unwrap();
    let mut first = br#"{"a":"\u0000"#.to_vec();
    first.resize(3 * 1024 * 1024, b'x');
    let first = axum::body::Bytes::from(first);
    let refuses_a_body = |operation: &serde_json::Value| {
        let why = operation["responses"]["400"]["description"].as_str();
        why.is_some_and(|why| why.starts_with("a body was sent"))
    };
    let mut asked = Vec::new();
    for (app, entry) in scarab_server::route_table().iter().flat_map(|entry| {
        let guarded = entry.op.class.mode().is_some();
        let apps = [Some(&open), (!guarded).then_some(&with_step_up)];
        apps.into_iter().flatten().map(move |app| (app, entry))
    }) {
        // `restart` is the old name of `rerun`, with the same handler, and is
        // left out of the document on purpose (serve/routes.rs).
        let documented = match entry.path {
            "/v1/runs/{id}/steps/{step}/restart" => "/v1/runs/{id}/steps/{step}/rerun",
            path => path,
        };
        // The document names a wildcard without its star.
        let operation = &doc["paths"][documented.replace("{*", "{")]
            [entry.method.as_str().to_lowercase().as_str()];
        if ["GET", "OPTIONS"].contains(&entry.method.as_str())
            || operation["requestBody"].is_object()
            || refuses_a_body(operation)
        {
            continue;
        }
        assert!(operation.is_object(), "{} is not documented", entry.path);
        let uri: Vec<&str> = entry
            .path
            .split('/')
            .map(|part| if part.starts_with('{') { "x" } else { part })
            .collect();
        let chunks = futures::stream::iter([Ok::<_, std::io::Error>(first.clone())]);
        let request = Request::builder()
            .method(entry.method.clone())
            .uri(uri.join("/"))
            .header("content-type", "application/json")
            .body(Body::from_stream(chunks.chain(futures::stream::pending())))
            .unwrap();
        let what = format!("{} {}", entry.method, entry.path);
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            app.clone().oneshot(request),
        )
        .await
        .unwrap_or_else(|_| panic!("{what} waits for the body"))
        .unwrap();
        assert_ne!(answer.status(), StatusCode::PAYLOAD_TOO_LARGE, "{what}");
        let text = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&text).contains("NUL"), "{what}");
        asked.push(what);
    }
    for takes_away in [
        "DELETE /v1/me/tokens/{id}",
        "DELETE /v1/principals/{id}/access",
        "POST /v1/orgs/{org}/plugins/{name}/kill",
    ] {
        assert!(asked.iter().any(|a| a == takes_away), "{takes_away}");
    }
}

/// A NUL in a pipeline file of the repository, which YAML writes as an escape,
/// refuses that file and says why: the compiled pipeline is stored as `jsonb`.
/// Kills: a dispatch of such a file as a 500.
#[tokio::test]
async fn a_nul_in_a_pipeline_file_refuses_the_file() {
    let Some((tdb, db)) = pg().await else {
        return;
    };
    let forge = FakeForge::new()
        .with_file(
            ".scarab/ship.yaml",
            "on:\n  manual: {}\nsteps:\n  - { id: ship, image: busybox, command: [\"a\\0b\"] }\n",
        )
        .with_commit("refs/heads/main", SHA);
    let app = router(state(db.clone()).with_forge(Arc::new(forge)));
    let (status, body) = post(
        &app,
        "/v1/repos/acme/web/dispatch",
        json!({ "ref": "refs/heads/main", "pipeline": "ship" }),
    )
    .await;
    assert!(status.is_client_error(), "{status}: {body}");
    assert!(body.contains("NUL"), "{body}");
    tdb.cleanup().await;
}

/// A push that brings such a file: the file is refused, by name and with the
/// reason, and the pipeline beside it runs.
/// Kills: a delivery that fails on the database, and with it every pipeline of
/// the push.
#[tokio::test]
async fn a_nul_in_a_pipeline_file_does_not_fail_the_push() {
    let Some((tdb, db)) = pg().await else {
        return;
    };
    let pipeline = |argument: &str| {
        format!("on:\n  push: {{}}\nsteps:\n  - {{ id: a, image: busybox, command: [\"{argument}\"] }}\n")
    };
    let forge = FakeForge::new()
        .with_file(".scarab/bad.yaml", pipeline(r"a\0b"))
        .with_file(".scarab/good.yaml", pipeline("true"))
        .with_commit("refs/heads/main", SHA);
    let app = router(
        state(db.clone())
            .with_forge(Arc::new(forge))
            .with_github_webhook_secret(b"hook".to_vec()),
    );
    let body = json!({
        "ref": "refs/heads/main",
        "after": SHA,
        "repository": { "name": "web", "owner": { "login": "acme" } }
    })
    .to_string();
    let request = Request::post("/webhooks/github")
        .header("x-github-event", "push")
        .header("x-github-delivery", "d1")
        .header(
            "x-hub-signature-256",
            scarab_forge_github::sign_hex(b"hook", body.as_bytes()),
        )
        .body(Body::from(body))
        .unwrap();
    let answer = app.oneshot(request).await.unwrap();
    assert_eq!(answer.status(), StatusCode::ACCEPTED);
    let said = axum::body::to_bytes(answer.into_body(), usize::MAX)
        .await
        .unwrap();
    let said: serde_json::Value = serde_json::from_slice(&said).unwrap();
    let refused = &said["refused"][0];
    assert_eq!(refused["pipeline"], ".scarab/bad.yaml", "{said}");
    assert!(refused.to_string().contains("NUL"), "{said}");
    assert_eq!(db.active_runs().await.unwrap().len(), 1, "{said}");
    tdb.cleanup().await;
}

/// A commit subject (or pull request title) holding a NUL is stored as the
/// Run's Headline without it: the forge's text is not the Run's to refuse.
#[tokio::test]
async fn a_nul_in_a_commit_subject_is_stripped_from_the_headline() {
    let Some((tdb, db)) = pg().await else {
        return;
    };
    let forge = FakeForge::new()
        .with_file(
            ".scarab/ci.yaml",
            "on:\n  push: {}\nsteps:\n  - { id: test, image: busybox, command: [\"true\"] }\n",
        )
        .with_commit("refs/heads/main", SHA);
    let push = Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        r#ref: "refs/heads/main".into(),
        after: SHA.into(),
        message: "fix\u{0} the build\n\nbody".into(),
        before: String::new(),
        changed_paths: Default::default(),
    };
    let out = trigger_runs_from_event(
        &forge,
        db.as_ref(),
        &FakeClock::new(1_000),
        AdmissionPorts::default(),
        &push,
    )
    .await
    .expect("the Run is created");
    assert_eq!(out.runs.len(), 1, "{:?}", out.refused);
    assert_eq!(
        db.run_trigger_title(&out.runs[0]).await.unwrap().as_deref(),
        Some("fix the build")
    );
    tdb.cleanup().await;
}

/// A Step's results holding a NUL, in a value or a name, are stored with each
/// NUL replaced by U+FFFD: the results arrive, and the reader can see where
/// the text was changed.
#[tokio::test]
async fn a_nul_in_step_results_is_replaced_not_a_500() {
    let Some((tdb, db)) = pg().await else {
        return;
    };
    let run = RunId("r1".into());
    let step = StepId("deploy".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.create_step_run(&run, &step, None, &[], Timestamp(0))
        .await
        .unwrap();
    db.record_attempt(
        &run,
        &step,
        &Attempt {
            id: AttemptId("a1".into()),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        },
    )
    .await
    .unwrap();
    db.record_step_transition(&run, &step, StepStatus::Pending, StepStatus::Running)
        .await
        .unwrap();
    const SECRET: &[u8] = b"results-secret";
    let app = router(state(db.clone()).with_results_token_secret(SECRET.to_vec()));
    let token = scarab_forge_github::sign_hex(
        SECRET,
        results_token_message("r1", "deploy", "a1").as_bytes(),
    );
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs/r1/steps/deploy/results")
                .header("content-type", "application/json")
                .header("x-scarab-attempt", "a1")
                .header("x-scarab-results-token", token)
                .body(Body::from(
                    json!({ "url": "a\u{0}b", "list": ["c\u{0}"], "k\u{0}": 1 }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let results = db.step_results(&run, &step).await.unwrap();
    assert_eq!(results.get("url"), Some(&json!("a\u{FFFD}b")));
    assert_eq!(results.get("list"), Some(&json!(["c\u{FFFD}"])));
    assert_eq!(results.get("k\u{FFFD}"), Some(&json!(1)));
    tdb.cleanup().await;
}
