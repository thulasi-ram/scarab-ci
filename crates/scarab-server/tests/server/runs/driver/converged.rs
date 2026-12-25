//! Converged-wiring acceptance (ADR-0016, 0004): a run created through the API
//! is driven to completion end-to-end by the in-process background driver — no
//! manual ticking. Hermetic: real engine over InMemoryDb + a fake executor (the
//! true external, mocked at the boundary — ADR-0017).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{Clock, Db, Executor, RunId, RunStatus};
use scarab_server::state::health::DriverHealth;
use scarab_server::{converged, router, AppState, LogService};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb, InMemoryObjectStore};

async fn create_run(app: &axum::Router) -> String {
    let body = serde_json::json!({
        "pipeline": {
            "ir_version": 1,
            "steps": [{ "id": "build", "image": "busybox:latest", "command": ["echo", "hi"] }]
        }
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    v["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn background_driver_runs_a_pipeline_end_to_end() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock: Arc<FakeClock> = Arc::new(FakeClock::new(1_000));
    let exec: Arc<FakeExecutor> = Arc::new(FakeExecutor::new());
    exec.script_outcome(ExecState::Succeeded);

    let store = Arc::new(InMemoryObjectStore::new());
    let logs = Arc::new(LogService::new(store, db.clone()));
    let app = router(AppState::new(db.clone(), clock.clone(), logs));

    // Create the run through the dogfooded API.
    let id = create_run(&app).await;
    let run = RunId(id.clone());

    // Spawn the converged background driver over the same durable state.
    let db_dyn: Arc<dyn Db> = db.clone();
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let exec_dyn: Arc<dyn Executor> = exec.clone();
    let driver = Arc::new(DriverHealth::new());
    let handle = converged::spawn_driver(
        db_dyn,
        clock_dyn,
        exec_dyn,
        None,
        None,
        Arc::new(scarab_testkit::InMemoryIdentities::new()),
        None,
        "conv-1".to_string(),
        Duration::from_millis(10),
        30_000,
        3_600_000,
        None,
        scarab_engine::DEFAULT_DEPOT_OUTAGE_WAIT_MS,
        "http://scarab.test".to_string(),
        true,
        driver.clone(),
        scarab_engine::AttemptWakes::new(),
    );

    // Wait for the driver to carry the run to Succeeded.
    let completed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if db.run_status(&run).await.unwrap() == Some(RunStatus::Succeeded) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    handle.abort();
    assert!(completed.is_ok(), "driver did not complete the run in time");
    // git-bug afa9f07: the real Scheduler reported its lease asks, as the
    // holder, through the driver's pulse.
    let pulse = driver.pulse();
    assert!(pulse.held(), "the driver's scheduler holds the lease");
    assert!(pulse.asks() > 0);
    assert_eq!(driver.stalled(scarab_server::config::STALLED_AFTER), None);

    // And the API reflects it.
    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/v1/runs/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status["status"], "succeeded");
}

/// git-bug afa9f07: `/livez` answers 503, with the reason, when this
/// replica's driver has made no progress for its stalled-after limit,
/// leader or not; `/healthz` stays a plain process check.
#[tokio::test(start_paused = true)]
async fn livez_fails_for_a_stalled_driver() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock: Arc<FakeClock> = Arc::new(FakeClock::new(1_000));
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let driver = Arc::new(DriverHealth::new());
    let app = router(AppState::new(db, clock, logs).with_driver_health(driver.clone()));
    let get = |uri: &'static str| {
        let app = app.clone();
        async move {
            let resp = app
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    };

    // A driver that just asked for the lease: live.
    driver.pulse().record(false);
    assert_eq!(get("/livez").await.0, StatusCode::OK);
    // A replica waiting to take over whose driver made no progress since.
    tokio::time::advance(scarab_server::config::STALLED_AFTER + Duration::from_secs(1)).await;
    let (status, body) = get("/livez").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("does not hold the scheduler lease"), "{body}");
    // The lease holder: live after it asks, stalled without progress.
    driver.pulse().record(true);
    assert_eq!(get("/livez").await.0, StatusCode::OK);
    tokio::time::advance(scarab_server::config::STALLED_AFTER + Duration::from_secs(1)).await;
    let (status, body) = get("/livez").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("holds the scheduler lease"), "{body}");
    // The operator's limit, not the default, decides.
    let driver = Arc::new(DriverHealth::with_limits(
        Duration::from_secs(120),
        Duration::from_secs(300),
    ));
    let app = router(
        AppState::new(
            Arc::new(InMemoryDb::new()),
            Arc::new(FakeClock::new(1_000)),
            Arc::new(LogService::new(
                Arc::new(InMemoryObjectStore::new()),
                Arc::new(InMemoryDb::new()),
            )),
        )
        .with_driver_health(driver.clone()),
    );
    tokio::time::advance(Duration::from_secs(200)).await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/livez")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "200s is under the 300s limit"
    );
    assert_eq!(get("/healthz").await.0, StatusCode::OK);
}
