//! Observability surface (ADR-0053), hermetic: /metrics exposes the run/
//! outbox gauges in Prometheus text form, /readyz reflects dependency health,
//! and every response carries a correlating x-request-id.

mod metrics_reference;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{RunId, RunStatus};
use scarab_server::serve::metrics_listener::metrics_router;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, InMemoryDb, InMemoryObjectStore};

fn app(db: Arc<InMemoryDb>) -> axum::Router {
    let store = Arc::new(InMemoryObjectStore::new());
    let logs = Arc::new(LogService::new(store.clone(), db.clone()));
    router(AppState::new(db, Arc::new(FakeClock::new(1_000)), logs).with_artifact_store(store))
}

async fn text(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn metrics_expose_run_and_outbox_gauges() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    db.seed_run(&RunId("r1".into()), RunStatus::Running);
    db.seed_run(&RunId("r2".into()), RunStatus::Succeeded);
    db.seed_run(&RunId("r3".into()), RunStatus::Succeeded);

    let resp = app(db)
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; version=0.0.4")
    );
    let body = text(resp).await;
    assert!(
        body.contains(r#"scarab_runs{status="running"} 1"#),
        "{body}"
    );
    assert!(
        body.contains(r#"scarab_runs{status="succeeded"} 2"#),
        "{body}"
    );
    assert!(body.contains("scarab_outbox_depth 0"), "{body}");
    // ba921db: forge delivery failures are counted, not just logged — the series
    // is exposed (at 0 in a fresh process) so an alert can be written against it
    // before anything has broken.
    assert!(
        body.contains("# TYPE scarab_forge_status_failures_total counter"),
        "{body}"
    );
    assert!(
        body.contains("scarab_forge_status_failures_total 0"),
        "{body}"
    );
    assert!(
        body.contains("scarab_forge_status_dead_lettered_total 0"),
        "{body}"
    );
}

/// The age is that of a status, not of other work that waits.
#[tokio::test]
async fn metrics_give_the_age_of_the_oldest_status_not_posted() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    for (kind, at) in [
        (scarab_engine::LAUNCH_STEP, 1_000),
        (scarab_engine::CHECK_LANE_CHANGED, 11_000),
        (scarab_engine::RUN_STATUS_CHANGED, 21_000),
    ] {
        let msg = scarab_engine::OutboxMessage {
            id: scarab_engine::OutboxId(0),
            run: RunId("r1".into()),
            kind: kind.into(),
            payload: serde_json::json!({}),
            idempotency_key: kind.into(),
            at: scarab_engine::Timestamp(at),
        };
        db.enqueue_outbox(&msg).await.unwrap();
    }
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(AppState::new(db, Arc::new(FakeClock::new(41_000)), logs));
    let req = Request::builder().uri("/metrics");
    let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let body = text(resp).await;
    assert!(
        body.contains("scarab_forge_status_oldest_seconds 30\n"),
        "{body}"
    );
}

#[tokio::test]
async fn readyz_is_ok_and_every_response_carries_a_request_id() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let app = app(db);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().contains_key("x-request-id"),
        "request id stamped"
    );

    // An inbound id is honored (correlation across services).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .header("x-request-id", "corr-123")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok()),
        Some("corr-123")
    );
}

/// With `SCARAB_METRICS_ADDR` the metrics are on that port and nowhere else.
/// Kills: both ports open; the API on the port that asks for no credential; the
/// web UI's 200 in place of the 404.
#[tokio::test]
async fn metrics_leave_the_api_port_when_they_have_one() {
    let store = Arc::new(InMemoryObjectStore::new());
    let db = Arc::new(InMemoryDb::new());
    let logs = Arc::new(LogService::new(store, db.clone()));
    let state = AppState::new(db, Arc::new(FakeClock::new(1_000)), logs).with_metrics_elsewhere();
    let (api, own) = (router(state.clone()), metrics_router(state));
    let answer = |app: &axum::Router, method: &str, uri: &str| {
        let req = Request::builder().method(method).uri(uri);
        app.clone().oneshot(req.body(Body::empty()).unwrap())
    };

    let moved = answer(&api, "GET", "/metrics").await.unwrap();
    assert_eq!(moved.status(), StatusCode::NOT_FOUND);
    assert!(!text(moved).await.contains("scarab_"));

    let read = answer(&own, "GET", "/metrics").await.unwrap();
    assert_eq!(read.status(), StatusCode::OK);
    assert!(text(read).await.contains("scarab_outbox_depth 0"));
    for (method, uri) in [
        ("GET", "/v1/auth/me"),
        ("GET", "/readyz"),
        ("GET", "/"),
        ("POST", "/metrics"),
    ] {
        let other = answer(&own, method, uri).await.unwrap();
        assert_eq!(other.status(), StatusCode::NOT_FOUND, "{method} {uri}");
    }
}

/// Anyone who can reach the port reads `/readyz`. Kills: a store's error,
/// which can name its address and bucket, in the answer.
#[tokio::test]
async fn an_unready_answer_names_the_check_and_not_its_error() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    // With no client, every call is a backend error.
    let store = Arc::new(scarab_storage_s3::S3Storage::new("ghost-bucket"));
    let app =
        router(AppState::new(db, Arc::new(FakeClock::new(1_000)), logs).with_artifact_store(store));
    let resp = app
        .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        text(resp).await,
        "store: the object store did not answer. The error is in the log of this Pod"
    );
}

/// A server whose database does not answer takes no requests. No database is
/// needed: a closed pool fails each call.
/// Kills: `/readyz` without its database check; the error in the answer.
#[tokio::test]
async fn a_server_without_its_database_is_not_ready() {
    let pool = sqlx::PgPool::connect_lazy("postgres://127.0.0.1:1/none").unwrap();
    pool.close().await;
    let db = Arc::new(PostgresDb::with_pool(pool));
    let store = Arc::new(InMemoryObjectStore::new());
    let logs = Arc::new(LogService::new(store.clone(), db.clone()));
    let app =
        router(AppState::new(db, Arc::new(FakeClock::new(1_000)), logs).with_artifact_store(store));
    let resp = app
        .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        text(resp).await,
        "db: the database did not answer. The error is in the log of this Pod"
    );
}

/// A request's span is current only while the request is polled. With a
/// `span.enter()` guard held across the handler's await, the span stayed
/// the thread's current span after the request yielded. A request that then
/// finished on another worker left its closed span on the first worker's
/// span stack, and the next span made there panicked in tracing-subscriber's
/// registry ("tried to clone a span that already closed"), failing that
/// request (the e2e plugin-argocd pass on PR #205). Kills: the guard held
/// across the await.
#[test]
fn a_waiting_request_leaves_no_span_entered_on_its_thread() {
    use std::future::Future;
    use std::sync::Mutex;
    use std::task::{Context, Poll, Waker};

    let _default = tracing::subscriber::set_default(tracing_subscriber::registry());
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let released = Arc::new(Mutex::new(Some(released)));
    let seen = Arc::new(Mutex::new(None::<&'static str>));
    let handler = {
        let (released, seen) = (released.clone(), seen.clone());
        move || async move {
            *seen.lock().unwrap() = tracing::Span::current().metadata().map(|m| m.name());
            let rx = released.lock().unwrap().take().expect("one request");
            let _ = rx.await;
            "ok"
        }
    };
    let app = axum::Router::new()
        .route("/wait", axum::routing::get(handler))
        .layer(axum::middleware::from_fn(
            scarab_server::request_id_middleware,
        ));

    let mut call =
        Box::pin(app.oneshot(Request::builder().uri("/wait").body(Body::empty()).unwrap()));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(
        call.as_mut().poll(&mut cx).is_pending(),
        "the handler waits"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        Some("request"),
        "the handler runs in the request span"
    );
    assert_eq!(
        tracing::Span::current().metadata().map(|m| m.name()),
        None,
        "the waiting request's span is still entered on this thread"
    );

    release.send(()).unwrap();
    let resp = match call.as_mut().poll(&mut cx) {
        Poll::Ready(r) => r.unwrap(),
        Poll::Pending => panic!("the request finishes once released"),
    };
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().contains_key("x-request-id"));
    assert!(tracing::Span::current().is_none());
}
