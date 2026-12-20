//! What a request must pass before the Depot reads its body: the token on
//! every body route, and the blob PUT budget on the blob route. Both are
//! asserted on a body that records whether it was polled, because the status
//! alone does not show that the body stayed unread.
//!
//! Neither leg reaches Postgres, so the state's pool is never connected and
//! these run without `SCARAB_TEST_DATABASE_URL`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::StatusCode;
use tower::ServiceExt;

use scarab_executor_k8s::workspace_token::{self, WORKSPACE_TOKEN_HEADER};
use scarab_storage_s3::S3Storage;

use super::super::*;

/// A state over two tempdirs whose database pool is never connected.
fn bare_state(dir: &std::path::Path) -> WorkspaceState {
    let warm = dir.join("warm");
    let cold = dir.join("cold");
    std::fs::create_dir_all(&warm).expect("mkdir warm");
    std::fs::create_dir_all(&cold).expect("mkdir cold");
    let cold = Arc::new(S3Storage::local(&cold).expect("cold store"));
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://depot-test@127.0.0.1:1/unused")
        .expect("the URL parses");
    open_state(&warm, cold, b"export-secret".to_vec(), db).expect("open the workspace state")
}

/// A two-byte body that sets `polled` when the server first asks it for
/// bytes.
fn watched_body(polled: &Arc<AtomicBool>) -> Body {
    let polled = polled.clone();
    Body::from_stream(futures::stream::once(async move {
        polled.store(true, Ordering::SeqCst);
        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"{}"))
    }))
}

/// No token on any route that takes a body: 401, and the body is never
/// polled. Before the token check moved into an extractor ahead of the body
/// extractor, the blob route buffered up to 2 GiB for a caller with no
/// token, and the tree, `/have` and drain routes up to their own limits.
#[tokio::test]
async fn a_body_route_without_a_token_answers_401_without_reading_the_body() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = bare_state(tmp.path());
    let hash = "a".repeat(64);
    for (method, uri) in [
        ("PUT", format!("/v1/cas/blobs/{hash}")),
        ("PUT", format!("/v1/cas/trees/{hash}")),
        ("POST", "/v1/cas/have".to_string()),
        ("POST", "/v1/drains".to_string()),
    ] {
        let polled = Arc::new(AtomicBool::new(false));
        let request = axum::http::Request::builder()
            .method(method)
            .uri(&uri)
            // JSON, so the `/have` and drain extractors would read the body
            // rather than refuse the content type first.
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(watched_body(&polled))
            .expect("request");
        let response = build_router(state.clone())
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
        assert!(
            !polled.load(Ordering::SeqCst),
            "{method} {uri}: the body was read before the token was checked"
        );
    }
}

/// With the replica's blob PUT budget held in full, a PUT waits
/// [`BLOB_PUT_BUDGET_WAIT`] and is refused with 503 and `Retry-After`, its
/// body unread when the answer is given. The clock is paused, so the wait passes as soon as nothing
/// else can run.
#[tokio::test(start_paused = true)]
async fn a_blob_put_over_a_full_budget_answers_503_without_reading_the_body() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = bare_state(tmp.path());
    let _held = state
        .blob_put_budget
        .clone()
        .try_acquire_many_owned(BLOB_PUT_BUDGET_BYTES)
        .expect("the budget starts full");
    let token = workspace_token::mint(
        b"export-secret",
        &workspace_token::browse_claims(i64::MAX / 2),
    );

    let polled = Arc::new(AtomicBool::new(false));
    let request = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("/v1/cas/blobs/{}", hash_hex(b"{}")))
        .header(WORKSPACE_TOKEN_HEADER, token)
        .header(axum::http::header::CONTENT_LENGTH, "2")
        .body(watched_body(&polled))
        .expect("request");
    let response = build_router(state.clone())
        .oneshot(request)
        .await
        .expect("response");

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        response
            .headers()
            .contains_key(axum::http::header::RETRY_AFTER),
        "a 503 for a full budget says when to retry"
    );
    assert!(
        !polled.load(Ordering::SeqCst),
        "the body was read before its share of the budget was granted"
    );
}

/// Over a real connection, a large blob PUT refused for a full budget gets
/// its 503, not a reset connection. The client has sent part of its 32 MiB
/// body by the time the Depot answers; closing with those bytes unread made
/// the kernel reset the connection, which can discard the 503 before the
/// client reads it, and then the drain restarts its whole leg (flow audit
/// 0.25.0 M2). Takes [`BLOB_PUT_BUDGET_WAIT`] of real time.
///
/// Mutation killed: drop `discard_body` from `read_blob_body`; the PUT then
/// ends in a transport error (connection reset or broken pipe).
#[tokio::test]
async fn a_large_blob_put_over_a_full_budget_gets_its_503_over_a_real_connection() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = bare_state(tmp.path());
    let _held = state
        .blob_put_budget
        .clone()
        .try_acquire_many_owned(BLOB_PUT_BUDGET_BYTES)
        .expect("the budget starts full");
    let token = workspace_token::mint(
        b"export-secret",
        &workspace_token::browse_claims(i64::MAX / 2),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("address");
    let router = build_router(state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await });

    let body = vec![7u8; 32 * 1024 * 1024];
    let response = reqwest::Client::new()
        .put(format!("http://{addr}/v1/cas/blobs/{}", hash_hex(&body)))
        .header(WORKSPACE_TOKEN_HEADER, token)
        .body(body)
        .send()
        .await
        .expect("the client reads an answer, not a reset connection");
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        response
            .headers()
            .contains_key(reqwest::header::RETRY_AFTER),
        "a 503 for a full budget says when to retry"
    );
    server.abort();
}

/// A blob PUT with no length (no exact body size, no `Content-Length`) is
/// stored. A `scarab-wsfetch` image from before 4c06a321b sends one from
/// `make_durable`, and refusing it would fail its drain during a rollout.
#[tokio::test]
async fn a_blob_put_without_a_length_is_stored() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = bare_state(tmp.path());
    let token = workspace_token::mint(
        b"export-secret",
        &workspace_token::browse_claims(i64::MAX / 2),
    );

    let polled = Arc::new(AtomicBool::new(false));
    let request = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("/v1/cas/blobs/{}", hash_hex(b"{}")))
        .header(WORKSPACE_TOKEN_HEADER, token)
        .body(watched_body(&polled))
        .expect("request");
    let response = build_router(state.clone())
        .oneshot(request)
        .await
        .expect("response");

    assert_eq!(response.status(), StatusCode::CREATED);
}

/// A blob PUT with no length takes the whole budget: with one byte of it
/// held elsewhere, it waits [`BLOB_PUT_BUDGET_WAIT`] and gets 503, its body
/// unread. The clock is paused, so the wait passes as soon as nothing else
/// can run.
#[tokio::test(start_paused = true)]
async fn a_blob_put_without_a_length_needs_the_whole_budget() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = bare_state(tmp.path());
    let _one_byte = state
        .blob_put_budget
        .clone()
        .try_acquire_many_owned(1)
        .expect("the budget starts full");
    let token = workspace_token::mint(
        b"export-secret",
        &workspace_token::browse_claims(i64::MAX / 2),
    );

    let polled = Arc::new(AtomicBool::new(false));
    let request = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("/v1/cas/blobs/{}", hash_hex(b"{}")))
        .header(WORKSPACE_TOKEN_HEADER, token)
        .body(watched_body(&polled))
        .expect("request");
    let response = build_router(state.clone())
        .oneshot(request)
        .await
        .expect("response");

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!polled.load(Ordering::SeqCst), "the body was read");
}

/// A blob PUT whose body stops arriving is dropped with 408 after
/// [`BLOB_BODY_IDLE`], and its share of the budget is free again: a caller
/// that sends headers and no bytes cannot hold the budget. The clock is
/// paused, so the idle bound passes as soon as nothing else can run.
#[tokio::test(start_paused = true)]
async fn a_stalled_blob_put_answers_408_and_frees_its_share() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = bare_state(tmp.path());
    let token = workspace_token::mint(
        b"export-secret",
        &workspace_token::browse_claims(i64::MAX / 2),
    );

    let never = futures::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
    let request = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("/v1/cas/blobs/{}", hash_hex(b"{}")))
        .header(WORKSPACE_TOKEN_HEADER, token)
        .header(axum::http::header::CONTENT_LENGTH, "2")
        .body(Body::from_stream(never))
        .expect("request");
    let response = build_router(state.clone())
        .oneshot(request)
        .await
        .expect("response");

    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(
        state.blob_put_budget.available_permits(),
        BLOB_PUT_BUDGET_BYTES as usize,
        "the stalled request's share went back to the budget"
    );
}
