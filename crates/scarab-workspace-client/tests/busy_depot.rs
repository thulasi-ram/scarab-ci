//! A Depot replica whose blob PUT budget stays full answers 503 with
//! `Retry-After`. The in-Pod drain's client waits that out on the one PUT
//! instead of failing it, which would restart the drain's whole ingest and
//! spend its outage window. The control plane's client keeps failing at once.
//!
//! The Depot here is a stand-in: one fallback handler that refuses the first
//! blob PUTs as a full budget does, then takes the blob. What is under test is
//! the client's own handling of that answer, so nothing else is needed.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use axum::http::{header, Method, StatusCode, Uri};
use axum::response::IntoResponse;
use scarab_storage::{Cas, StorageError};
use scarab_workspace_client::WorkspaceClient;

/// A stand-in Depot that answers the first `busy` blob PUTs with 503 and
/// `Retry-After: 1`, and every later one with 201. Its address, and the count
/// of blob PUTs it was sent.
async fn busy_depot(busy: u32) -> (String, Arc<AtomicU32>) {
    let puts = Arc::new(AtomicU32::new(0));
    let counter = puts.clone();
    let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
        let counter = counter.clone();
        async move {
            if method != Method::PUT || !uri.path().starts_with("/v1/cas/blobs/") {
                return StatusCode::NOT_FOUND.into_response();
            }
            if counter.fetch_add(1, Ordering::SeqCst) < busy {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::RETRY_AFTER, "1")],
                    "blob PUT budget full",
                )
                    .into_response()
            } else {
                StatusCode::CREATED.into_response()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://{addr}"), puts)
}

#[tokio::test]
async fn a_busy_depot_is_waited_out_on_the_put_only_by_a_client_that_opts_in() {
    // The drain's client: two refusals, then the PUT lands, in one call.
    let (base, puts) = busy_depot(2).await;
    let drain = WorkspaceClient::new(base, "token").with_busy_wait();
    let started = std::time::Instant::now();
    let blob = drain
        .put_blob(b"output bytes")
        .await
        .expect("stored after the Depot had room");
    assert_eq!(blob.0, scarab_storage::sha256_hex(b"output bytes"));
    assert_eq!(
        puts.load(Ordering::SeqCst),
        3,
        "two 503s, then the PUT that landed"
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(2),
        "each try waited for the Retry-After, took {:?}",
        started.elapsed()
    );

    // A client that did not opt in gets the 503 back from the first try.
    let (base, puts) = busy_depot(2).await;
    let plain = WorkspaceClient::new(base, "token");
    match plain.put_blob(b"output bytes").await {
        Err(StorageError::Status { status: 503, .. }) => {}
        other => panic!("expected the 503 back, got {other:?}"),
    }
    assert_eq!(puts.load(Ordering::SeqCst), 1, "one try, no wait");
}
